//! macOS Hypervisor.framework backend for Apple Silicon (ARM64 guests).
//!
//! The ARM flavour of `Hypervisor.framework` shares little more than its name
//! with the Intel one used by `hvf.rs`: exits are described by the
//! architectural syndrome register (ESR_EL2), which names the register, size
//! and direction of an MMIO access, so no instruction decoder is needed.
//!
//! This backend runs ARM64 guests only. It is separate from the x86
//! [`Vcpu`](super::Vcpu) interface, whose registers and port I/O have no ARM
//! equivalent; x86 guests keep using the interpreter on these hosts.
//!
//! The framework allows one VM per process, and a vCPU can only be used by the
//! thread that created it (hence [`ArmVcpu`] is not `Send`).

mod access;

use crate::memory::GuestMemory;
use crate::{Result, VmmError};
use access::{Access, Translation};
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ffi::{CStr, c_void};
use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

// ---------------------------------------------------------------------------
// Hypervisor.framework FFI (Apple Silicon).
// ---------------------------------------------------------------------------

type HvReturn = u32;
type HvVcpu = u64;

const HV_SUCCESS: HvReturn = 0;
const HV_DENIED: HvReturn = 0xFAE9_4007;
const HV_UNSUPPORTED: HvReturn = 0xFAE9_400F;

const HV_MEMORY_READ: u64 = 1 << 0;
const HV_MEMORY_WRITE: u64 = 1 << 1;
const HV_MEMORY_EXEC: u64 = 1 << 2;

const HV_EXIT_REASON_CANCELED: u32 = 0;
const HV_EXIT_REASON_EXCEPTION: u32 = 1;
const HV_EXIT_REASON_VTIMER_ACTIVATED: u32 = 2;

const HV_REG_PC: u32 = 31;
const HV_REG_CPSR: u32 = 34;
const HV_SYS_REG_MPIDR_EL1: u16 = 0xC005;
const HV_SYS_REG_ID_AA64DFR0_EL1: u16 = 0xC028;
const HV_SYS_REG_SCTLR_EL1: u16 = 0xC080;
const HV_SYS_REG_TTBR0_EL1: u16 = 0xC100;
const HV_SYS_REG_TTBR1_EL1: u16 = 0xC101;
const HV_SYS_REG_TCR_EL1: u16 = 0xC102;
const HV_SYS_REG_SP_EL0: u16 = 0xC208;
const HV_SYS_REG_SP_EL1: u16 = 0xE208;

/// `hv_vcpu_exit_t`, with the nested `hv_vcpu_exit_exception_t`.
#[repr(C)]
struct HvVcpuExit {
    reason: u32,
    exception: HvException,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct HvException {
    syndrome: u64,
    virtual_address: u64,
    physical_address: u64,
}

#[link(name = "Hypervisor", kind = "framework")]
unsafe extern "C" {
    fn hv_vm_create(config: *mut c_void) -> HvReturn;
    fn hv_vm_destroy() -> HvReturn;
    fn hv_vm_map(addr: *mut c_void, ipa: u64, size: usize, flags: u64) -> HvReturn;
    fn hv_vm_unmap(ipa: u64, size: usize) -> HvReturn;
    fn hv_vcpu_create(
        vcpu: *mut HvVcpu,
        exit: *mut *const HvVcpuExit,
        config: *mut c_void,
    ) -> HvReturn;
    fn hv_vcpu_destroy(vcpu: HvVcpu) -> HvReturn;
    fn hv_vcpu_run(vcpu: HvVcpu) -> HvReturn;
    fn hv_vcpus_exit(vcpus: *const HvVcpu, count: u32) -> HvReturn;
    fn hv_vcpu_get_reg(vcpu: HvVcpu, reg: u32, value: *mut u64) -> HvReturn;
    fn hv_vcpu_set_reg(vcpu: HvVcpu, reg: u32, value: u64) -> HvReturn;
    fn hv_vcpu_get_sys_reg(vcpu: HvVcpu, reg: u16, value: *mut u64) -> HvReturn;
    fn hv_vcpu_set_sys_reg(vcpu: HvVcpu, reg: u16, value: u64) -> HvReturn;
    fn hv_vcpu_get_simd_fp_reg(vcpu: HvVcpu, reg: u32, value: *mut [u8; 16]) -> HvReturn;
    /// Its last argument is in a SIMD register: see `set_simd`.
    fn hv_vcpu_set_simd_fp_reg();
    fn hv_vcpu_set_vtimer_offset(vcpu: HvVcpu, offset: u64) -> HvReturn;
}

unsafe extern "C" {
    /// libSystem: makes code written as data visible to instruction fetches.
    fn sys_icache_invalidate(start: *mut c_void, len: usize);
    /// The host counter the virtual one is derived from.
    fn mach_absolute_time() -> u64;
    fn os_release(object: *mut c_void);
}

/// The counter of the host now.
pub fn host_counter() -> u64 {
    // SAFETY: no arguments.
    unsafe { mach_absolute_time() }
}

/// The interrupt controller functions, new in macOS 15. They are looked up at
/// run time so that CardBox still starts on older versions.
struct GicApi {
    config_create: unsafe extern "C" fn() -> *mut c_void,
    set_distributor_base: unsafe extern "C" fn(*mut c_void, u64) -> HvReturn,
    set_redistributor_base: unsafe extern "C" fn(*mut c_void, u64) -> HvReturn,
    redistributor_region_size: unsafe extern "C" fn(*mut usize) -> HvReturn,
    create: unsafe extern "C" fn(*mut c_void) -> HvReturn,
    set_spi: unsafe extern "C" fn(u32, bool) -> HvReturn,
    set_msi_region_base: unsafe extern "C" fn(*mut c_void, u64) -> HvReturn,
    set_msi_range: unsafe extern "C" fn(*mut c_void, u32, u32) -> HvReturn,
    send_msi: unsafe extern "C" fn(u64, u32) -> HvReturn,
}

fn gic_api() -> Result<&'static GicApi> {
    static API: OnceLock<Option<GicApi>> = OnceLock::new();
    fn find(name: &CStr) -> Option<*mut c_void> {
        // SAFETY: a C string; the framework is linked, so already loaded.
        let p = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
        (!p.is_null()).then_some(p)
    }
    // SAFETY: the types are those declared in hv_gic.h, hv_gic_config.h and
    // hv_gic_parameters.h.
    let load = || unsafe {
        use std::mem::transmute;
        Some(GicApi {
            config_create: transmute::<*mut c_void, unsafe extern "C" fn() -> *mut c_void>(find(
                c"hv_gic_config_create",
            )?),
            set_distributor_base: transmute::<
                *mut c_void,
                unsafe extern "C" fn(*mut c_void, u64) -> HvReturn,
            >(find(c"hv_gic_config_set_distributor_base")?),
            set_redistributor_base: transmute::<
                *mut c_void,
                unsafe extern "C" fn(*mut c_void, u64) -> HvReturn,
            >(find(c"hv_gic_config_set_redistributor_base")?),
            redistributor_region_size: transmute::<
                *mut c_void,
                unsafe extern "C" fn(*mut usize) -> HvReturn,
            >(find(
                c"hv_gic_get_redistributor_region_size",
            )?),
            create: transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void) -> HvReturn>(find(
                c"hv_gic_create",
            )?),
            set_spi: transmute::<*mut c_void, unsafe extern "C" fn(u32, bool) -> HvReturn>(find(
                c"hv_gic_set_spi",
            )?),
            set_msi_region_base: transmute::<
                *mut c_void,
                unsafe extern "C" fn(*mut c_void, u64) -> HvReturn,
            >(find(c"hv_gic_config_set_msi_region_base")?),
            set_msi_range: transmute::<
                *mut c_void,
                unsafe extern "C" fn(*mut c_void, u32, u32) -> HvReturn,
            >(find(c"hv_gic_config_set_msi_interrupt_range")?),
            send_msi: transmute::<*mut c_void, unsafe extern "C" fn(u64, u32) -> HvReturn>(find(
                c"hv_gic_send_msi",
            )?),
        })
    };
    API.get_or_init(load).as_ref().ok_or_else(|| {
        VmmError::HwUnavailable("the ARM interrupt controller needs macOS 15 or later".into())
    })
}

/// Drives the line of a shared peripheral interrupt (`intid` from 32) of the
/// VM of this process. Can be called from any thread.
pub fn set_spi(intid: u32, level: bool) {
    if let Ok(api) = gic_api() {
        // SAFETY: plain values; without a GIC the call returns an error.
        let r = unsafe { (api.set_spi)(intid, level) };
        if r != HV_SUCCESS {
            log::debug!("hv_gic_set_spi({intid}, {level}) failed: {r:#010x}");
        }
    }
}

fn check(what: &str, r: HvReturn) -> Result<()> {
    match r {
        HV_SUCCESS => Ok(()),
        HV_DENIED => Err(VmmError::HwUnavailable(format!(
            "{what}: denied; the program must be signed with the \
             com.apple.security.hypervisor entitlement"
        ))),
        HV_UNSUPPORTED => Err(VmmError::HwUnavailable(format!(
            "{what}: not supported by this Mac"
        ))),
        r => Err(VmmError::Backend(format!("{what} failed: {r:#010x}"))),
    }
}

// ---------------------------------------------------------------------------
// Guest memory.
// ---------------------------------------------------------------------------

/// Stage 2 pages of Apple Silicon: mappings must be aligned to this.
pub const HOST_PAGE: u64 = 16 * 1024;

/// Guest RAM of an ARM machine: the shared [`GuestMemory`] plus one RAM block
/// at the address ARM machines expect. The PC-style low megabyte that
/// `GuestMemory` always has is never mapped into the guest.
pub struct ArmMemory {
    inner: Arc<GuestMemory>,
    base: u64,
    size: u64,
    host: *mut u8,
}

// SAFETY: `host` points into the buffer owned by `inner`, which is itself
// `Send + Sync` and never moves or frees a region while it is alive.
unsafe impl Send for ArmMemory {}
unsafe impl Sync for ArmMemory {}

impl ArmMemory {
    pub fn new(base: u64, size: u64) -> Result<Self> {
        if size == 0 || !base.is_multiple_of(HOST_PAGE) || !size.is_multiple_of(HOST_PAGE) {
            return Err(VmmError::Backend(format!(
                "guest RAM {base:#x}+{size:#x} is not aligned to 16 KiB"
            )));
        }
        let mut mem = GuestMemory::new(1)?;
        let host = mem.add_region(base, size, false)?.host_ptr();
        if !(host as u64).is_multiple_of(HOST_PAGE) {
            return Err(VmmError::Backend(
                "the host memory of the guest is not aligned to 16 KiB".into(),
            ));
        }
        Ok(ArmMemory {
            inner: Arc::new(mem),
            base,
            size,
            host,
        })
    }

    pub fn base(&self) -> u64 {
        self.base
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// The shared memory object, for the devices that take one.
    pub fn shared(&self) -> Arc<GuestMemory> {
        self.inner.clone()
    }

    /// Copies code or data into RAM before the guest runs it.
    pub fn load_image(&self, addr: u64, data: &[u8]) -> Result<()> {
        let fits = addr >= self.base
            && (addr - self.base)
                .checked_add(data.len() as u64)
                .is_some_and(|end| end <= self.size);
        if !fits || !self.inner.load(addr, data) {
            return Err(VmmError::Backend(format!(
                "an image of {} bytes at {addr:#x} does not fit in guest RAM",
                data.len()
            )));
        }
        // SAFETY: the range was just checked to be inside the RAM buffer.
        unsafe {
            let start = self.host.add((addr - self.base) as usize);
            sys_icache_invalidate(start.cast(), data.len());
        }
        Ok(())
    }
}

impl Deref for ArmMemory {
    type Target = GuestMemory;

    fn deref(&self) -> &GuestMemory {
        &self.inner
    }
}

/// Host memory that can be shown to the guest outside its RAM, such as the
/// contents of a flash chip. The guest may read it at any time.
pub struct HostPages {
    ptr: *mut u8,
    layout: Layout,
}

// SAFETY: plain bytes, only accessed by copying through the pointer.
unsafe impl Send for HostPages {}
unsafe impl Sync for HostPages {}

impl HostPages {
    /// A copy of `data`, filled with zeros up to a whole number of pages.
    pub fn new(data: &[u8]) -> Result<Self> {
        let size = data.len().max(1).next_multiple_of(HOST_PAGE as usize);
        let layout = Layout::from_size_align(size, HOST_PAGE as usize)
            .map_err(|_| VmmError::OutOfMemory((size >> 20) as u32))?;
        // SAFETY: the size is not zero.
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err(VmmError::OutOfMemory((size >> 20) as u32));
        }
        let pages = HostPages { ptr, layout };
        pages.write(0, data);
        // SAFETY: the whole allocation.
        unsafe { sys_icache_invalidate(ptr.cast(), size) };
        Ok(pages)
    }

    pub fn size(&self) -> usize {
        self.layout.size()
    }

    fn contains(&self, at: usize, len: usize) -> bool {
        at.checked_add(len).is_some_and(|end| end <= self.size())
    }

    /// False, with nothing copied, if the range is not inside.
    pub fn read(&self, at: usize, data: &mut [u8]) -> bool {
        let ok = self.contains(at, data.len());
        if ok {
            // SAFETY: range checked.
            unsafe { self.ptr.add(at).copy_to(data.as_mut_ptr(), data.len()) };
        }
        ok
    }

    /// False, with nothing copied, if the range is not inside.
    pub fn write(&self, at: usize, data: &[u8]) -> bool {
        let ok = self.contains(at, data.len());
        if ok {
            // SAFETY: range checked.
            unsafe { self.ptr.add(at).copy_from(data.as_ptr(), data.len()) };
        }
        ok
    }
}

impl Drop for HostPages {
    fn drop(&mut self) {
        // SAFETY: allocated with this layout.
        unsafe { dealloc(self.ptr, self.layout) }
    }
}

/// Read-only memory of the VM of this process, which can be hidden.
pub struct RomView {
    address: u64,
    pages: Arc<HostPages>,
}

impl RomView {
    /// While hidden, reads are device accesses; writes always are.
    pub fn show(&self, visible: bool) -> Result<()> {
        let size = self.pages.size();
        // SAFETY: the VM keeps the pages alive; without a VM the calls fail.
        unsafe {
            if visible {
                let flags = HV_MEMORY_READ | HV_MEMORY_EXEC;
                check(
                    "hv_vm_map",
                    hv_vm_map(self.pages.ptr.cast(), self.address, size, flags),
                )
            } else {
                check("hv_vm_unmap", hv_vm_unmap(self.address, size))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// VM.
// ---------------------------------------------------------------------------

/// Where the interrupt controller appears in guest memory.
pub struct GicLayout {
    pub distributor: u64,
    pub redistributors: u64,
    /// The GICv2m frame that receives message signalled interrupts, and the
    /// interrupt numbers they may use.
    pub messages: u64,
    pub first_message: u32,
    pub message_count: u32,
}

/// Raises the message signalled interrupt `intid` of the VM of this process,
/// through the frame at `frame`. Can be called from any thread.
pub fn send_msi(frame: u64, intid: u32) {
    /// GICM_SETSPI_NSR.
    const SET_SPI: u64 = 0x40;
    if let Ok(api) = gic_api() {
        // SAFETY: plain values; bad ones return an error.
        let r = unsafe { (api.send_msi)(frame + SET_SPI, intid) };
        if r != HV_SUCCESS {
            log::debug!("hv_gic_send_msi({intid}) failed: {r:#010x}");
        }
    }
}

/// The virtual machine of this process, with its RAM mapped.
pub struct ArmVm {
    mem: ArmMemory,
    /// Kept until the VM, which may have them mapped, is destroyed.
    roms: Vec<Arc<HostPages>>,
}

impl ArmVm {
    /// Fails if this process already has a VM.
    pub fn new(mem: ArmMemory) -> Result<Self> {
        // SAFETY: a null configuration selects the defaults.
        check("hv_vm_create", unsafe {
            hv_vm_create(std::ptr::null_mut())
        })?;
        // From here on, dropping `vm` destroys the VM.
        let vm = ArmVm {
            mem,
            roms: Vec::new(),
        };
        // SAFETY: the buffer has this size and outlives the VM (see `Drop`).
        check("hv_vm_map", unsafe {
            hv_vm_map(
                vm.mem.host.cast(),
                vm.mem.base,
                vm.mem.size as usize,
                HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC,
            )
        })?;
        Ok(vm)
    }

    pub fn memory(&self) -> &ArmMemory {
        &self.mem
    }

    /// Shows `pages` to the guest as read-only memory at `address`.
    pub fn add_rom(&mut self, address: u64, pages: Arc<HostPages>) -> Result<RomView> {
        self.roms.push(pages.clone());
        let view = RomView { address, pages };
        view.show(true)?;
        Ok(view)
    }

    /// Adds the GICv3 built into macOS, which serves its registers, the
    /// processor interface and the timer interrupts without leaving the
    /// kernel. Must be called before any vCPU is created. Returns the size of
    /// the redistributor region.
    pub fn create_gic(&mut self, layout: &GicLayout) -> Result<u64> {
        let api = gic_api()?;
        let mut size = 0;
        // SAFETY: valid out pointer.
        check("hv_gic_get_redistributor_region_size", unsafe {
            (api.redistributor_region_size)(&mut size)
        })?;
        // SAFETY: the configuration is used and released only here.
        unsafe {
            let config = (api.config_create)();
            if config.is_null() {
                return Err(VmmError::Backend("hv_gic_config_create failed".into()));
            }
            let r = check(
                "hv_gic_config_set_distributor_base",
                (api.set_distributor_base)(config, layout.distributor),
            )
            .and_then(|()| {
                check(
                    "hv_gic_config_set_redistributor_base",
                    (api.set_redistributor_base)(config, layout.redistributors),
                )
            })
            .and_then(|()| {
                check(
                    "hv_gic_config_set_msi_region_base",
                    (api.set_msi_region_base)(config, layout.messages),
                )
            })
            .and_then(|()| {
                check(
                    "hv_gic_config_set_msi_interrupt_range",
                    (api.set_msi_range)(config, layout.first_message, layout.message_count),
                )
            })
            .and_then(|()| check("hv_gic_create", (api.create)(config)));
            os_release(config);
            r?;
        }
        Ok(size as u64)
    }

    /// Creates a vCPU owned by the calling thread. `index` becomes its
    /// affinity (MPIDR_EL1), which must be unique in the VM.
    pub fn create_vcpu(&self, index: u8) -> Result<ArmVcpu<'_>> {
        let mut id = 0;
        let mut exit = std::ptr::null();
        // SAFETY: valid out pointers; a null configuration is allowed.
        check("hv_vcpu_create", unsafe {
            hv_vcpu_create(&mut id, &mut exit, std::ptr::null_mut())
        })?;
        let vcpu = ArmVcpu {
            id,
            exit,
            kick: Arc::new(KickState {
                vcpu: Mutex::new(Some(id)),
                requested: AtomicBool::new(false),
            }),
            vm: self,
            _owner: PhantomData,
        };
        // Bit 31 is RES1.
        // SAFETY: called by the owning thread.
        check("hv_vcpu_set_sys_reg(MPIDR_EL1)", unsafe {
            hv_vcpu_set_sys_reg(id, HV_SYS_REG_MPIDR_EL1, 1 << 31 | index as u64)
        })?;
        // Performance counters, version 3. With a GIC the framework emulates
        // them, but only for a processor that says it has them; otherwise
        // they are undefined instructions, and Windows cannot do without.
        const PMU_VERSION: u64 = 0xF << 8;
        let mut features = 0;
        // SAFETY: called by the owning thread, valid out pointer.
        check("hv_vcpu_get_sys_reg(ID_AA64DFR0_EL1)", unsafe {
            hv_vcpu_get_sys_reg(id, HV_SYS_REG_ID_AA64DFR0_EL1, &mut features)
        })?;
        features = features & !PMU_VERSION | 1 << 8;
        // SAFETY: as above.
        check("hv_vcpu_set_sys_reg(ID_AA64DFR0_EL1)", unsafe {
            hv_vcpu_set_sys_reg(id, HV_SYS_REG_ID_AA64DFR0_EL1, features)
        })?;
        Ok(vcpu)
    }
}

impl Drop for ArmVm {
    fn drop(&mut self) {
        // The vCPUs borrow the VM, so they are gone. `mem` is freed after this.
        // SAFETY: this object is the only owner of the VM.
        let r = unsafe { hv_vm_destroy() };
        if r != HV_SUCCESS {
            log::error!("hv_vm_destroy failed: {r:#010x}");
        }
    }
}

// ---------------------------------------------------------------------------
// vCPU.
// ---------------------------------------------------------------------------

/// Device accesses of the guest. `size` is 1, 2, 4 or 8 bytes.
pub trait ArmBus {
    fn mmio_read(&mut self, addr: u64, size: u8) -> u64;
    fn mmio_write(&mut self, addr: u64, size: u8, value: u64);
}

/// The instruction used to call the hypervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conduit {
    Hvc,
    Smc,
}

/// Why [`ArmVcpu::run`] returned. The program counter is already past the
/// instruction that caused the exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArmExit {
    /// HVC or SMC: function and arguments are in the registers from X0.
    Hypercall { conduit: Conduit, imm: u16 },
    /// WFI or WFE: nothing to do until an interrupt arrives.
    WaitForInterrupt,
    /// The virtual timer fired; it stays masked until it is unmasked.
    VirtualTimer,
    /// [`ArmKicker::kick`] was called.
    Kicked,
}

/// Makes a vCPU leave the guest, from any thread.
#[derive(Clone)]
pub struct ArmKicker(Arc<KickState>);

struct KickState {
    /// None after the vCPU is destroyed.
    vcpu: Mutex<Option<HvVcpu>>,
    /// With a GIC, macOS forgets a request that comes while the vCPU is out
    /// of the guest (serving a device access), so it is noted here too.
    requested: AtomicBool,
}

impl ArmKicker {
    /// If the vCPU is not running, its next run returns at once. Does nothing
    /// after the vCPU is destroyed.
    pub fn kick(&self) {
        self.0.requested.store(true, Ordering::SeqCst);
        // The lock is held during the call, so the vCPU cannot be destroyed
        // (and its number reused) meanwhile.
        if let Some(id) = *self.0.vcpu.lock().unwrap() {
            // SAFETY: the vCPU exists; this call is allowed from any thread.
            unsafe { hv_vcpus_exit(&id, 1) };
        }
    }
}

pub struct ArmVcpu<'vm> {
    id: HvVcpu,
    /// Written by the framework on each exit. The raw pointer also makes this
    /// type `!Send`, as the framework requires.
    exit: *const HvVcpuExit,
    kick: Arc<KickState>,
    vm: &'vm ArmVm,
    _owner: PhantomData<*const ()>,
}

impl ArmVcpu<'_> {
    /// Starts at `pc` in EL1 with interrupts masked and the MMU off, as the
    /// Linux boot protocol and firmware expect. `x0` is the first argument.
    pub fn set_boot_state(&mut self, pc: u64, x0: u64) -> Result<()> {
        const EL1H_DAIF_MASKED: u64 = 0x3C5;
        for n in 0..31 {
            self.set_x(n, if n == 0 { x0 } else { 0 })?;
        }
        self.set_reg(HV_REG_CPSR, EL1H_DAIF_MASKED)?;
        self.set_reg(HV_REG_PC, pc)
    }

    /// General purpose register `n`; 31 is the zero register.
    pub fn x(&self, n: u8) -> Result<u64> {
        match n {
            0..=30 => self.reg(n as u32),
            _ => Ok(0),
        }
    }

    /// Writes to register 31 (the zero register) are discarded.
    pub fn set_x(&mut self, n: u8, value: u64) -> Result<()> {
        match n {
            0..=30 => self.set_reg(n as u32, value),
            _ => Ok(()),
        }
    }

    pub fn pc(&self) -> Result<u64> {
        self.reg(HV_REG_PC)
    }

    /// Makes the virtual counter of the guest start from zero at `origin`,
    /// a value of [`host_counter`]; the same for every vCPU of a VM.
    pub fn set_counter_origin(&mut self, origin: u64) -> Result<()> {
        // SAFETY: called by the owning thread.
        check("hv_vcpu_set_vtimer_offset", unsafe {
            hv_vcpu_set_vtimer_offset(self.id, origin)
        })
    }

    pub fn kicker(&self) -> ArmKicker {
        ArmKicker(self.kick.clone())
    }

    /// Runs the guest, serving its device accesses through `bus`, until
    /// something the caller must handle happens.
    pub fn run(&mut self, bus: &mut dyn ArmBus) -> Result<ArmExit> {
        loop {
            if self.kick.requested.swap(false, Ordering::SeqCst) {
                return Ok(ArmExit::Kicked);
            }
            // SAFETY: called by the owning thread (the type is `!Send`).
            check("hv_vcpu_run", unsafe { hv_vcpu_run(self.id) })?;
            // SAFETY: valid as long as the vCPU, and only written by
            // `hv_vcpu_run` on this thread.
            let (reason, ex) = unsafe { ((*self.exit).reason, (*self.exit).exception) };
            match reason {
                // Checked above; if nobody asked, the request was served before.
                HV_EXIT_REASON_CANCELED => {}
                HV_EXIT_REASON_VTIMER_ACTIVATED => return Ok(ArmExit::VirtualTimer),
                HV_EXIT_REASON_EXCEPTION => {
                    if let Some(exit) = self.exception(&ex, bus)? {
                        return Ok(exit);
                    }
                }
                r => return Err(VmmError::Backend(format!("unknown vCPU exit reason {r}"))),
            }
        }
    }

    fn exception(&mut self, ex: &HvException, bus: &mut dyn ArmBus) -> Result<Option<ArmExit>> {
        const EC_WFX: u64 = 0x01;
        const EC_HVC64: u64 = 0x16;
        const EC_SMC64: u64 = 0x17;
        const EC_SYSREG: u64 = 0x18;
        const EC_DATA_ABORT_LOWER: u64 = 0x24;
        let imm = ex.syndrome as u16;
        match ex.syndrome >> 26 & 0x3F {
            EC_WFX => {
                self.skip_instruction()?;
                Ok(Some(ArmExit::WaitForInterrupt))
            }
            // The return address of HVC is already the next instruction...
            EC_HVC64 => Ok(Some(ArmExit::Hypercall {
                conduit: Conduit::Hvc,
                imm,
            })),
            // ...while a trapped SMC points to itself.
            EC_SMC64 => {
                self.skip_instruction()?;
                Ok(Some(ArmExit::Hypercall {
                    conduit: Conduit::Smc,
                    imm,
                }))
            }
            // Registers the framework does not implement (debug, performance
            // counters...) read as zero and ignore writes.
            EC_SYSREG => {
                let read = ex.syndrome & 1 != 0;
                let reg = (ex.syndrome >> 5 & 31) as u8;
                log::debug!(
                    "system register {} ignored: S{}_{}_C{}_C{}_{}",
                    if read { "read" } else { "write" },
                    ex.syndrome >> 20 & 3,
                    ex.syndrome >> 14 & 7,
                    ex.syndrome >> 10 & 15,
                    ex.syndrome >> 1 & 15,
                    ex.syndrome >> 17 & 7,
                );
                if read {
                    self.set_x(reg, 0)?;
                }
                self.skip_instruction()?;
                Ok(None)
            }
            EC_DATA_ABORT_LOWER => {
                let Some(access) = DataAbort::decode(ex.syndrome) else {
                    self.undescribed_access(ex, bus)?;
                    self.skip_instruction()?;
                    return Ok(None);
                };
                let addr = ex.physical_address;
                if access.write {
                    let v = self.x(access.reg)? & access.mask();
                    bus.mmio_write(addr, access.size, v);
                } else {
                    let v = bus.mmio_read(addr, access.size);
                    self.set_x(access.reg, access.extend(v))?;
                }
                self.skip_instruction()?;
                Ok(None)
            }
            _ => Err(self.unhandled("unhandled exception", ex)),
        }
    }

    /// A device access that only the instruction tells about.
    fn undescribed_access(&mut self, ex: &HvException, bus: &mut dyn ArmBus) -> Result<()> {
        let tables = Translation {
            enabled: self.sys_reg(HV_SYS_REG_SCTLR_EL1)? & 1 != 0,
            tcr: self.sys_reg(HV_SYS_REG_TCR_EL1)?,
            tables: [
                self.sys_reg(HV_SYS_REG_TTBR0_EL1)?,
                self.sys_reg(HV_SYS_REG_TTBR1_EL1)?,
            ],
        };
        let mem = &self.vm.mem;
        let mut instruction = [0; 4];
        let access = tables
            .walk(mem, self.pc()?)
            .filter(|&at| mem.read(at, &mut instruction))
            .and_then(|_| Access::decode(u32::from_le_bytes(instruction)));
        let Some(access) = access else {
            let i = u32::from_le_bytes(instruction);
            return Err(self.unhandled(&format!("device access by instruction {i:#010x}"), ex));
        };
        let mut addr = ex.physical_address;
        for reg in access.registers.into_iter().flatten() {
            // Devices see 8 bytes at most at once.
            let mut value = [0; 16];
            if access.write {
                value = if access.simd {
                    self.simd(reg)?
                } else {
                    (self.x(reg)? as u128).to_le_bytes()
                };
            }
            for part in value[..access.size as usize].chunks_mut(8) {
                let n = part.len();
                if access.write {
                    let mut v = [0; 8];
                    v[..n].copy_from_slice(part);
                    bus.mmio_write(addr, n as u8, u64::from_le_bytes(v));
                } else {
                    let v = bus.mmio_read(addr, n as u8);
                    part.copy_from_slice(&v.to_le_bytes()[..n]);
                }
                addr += n as u64;
            }
            if !access.write {
                if access.simd {
                    self.set_simd(reg, value)?;
                } else {
                    let v = u128::from_le_bytes(value) as u64;
                    self.set_x(reg, access.extend(v))?;
                }
            }
        }
        if let Some(w) = access.writeback {
            let stack = if self.reg(HV_REG_CPSR)? & 1 != 0 {
                HV_SYS_REG_SP_EL1
            } else {
                HV_SYS_REG_SP_EL0
            };
            if w.base == 31 {
                let v = self.sys_reg(stack)?.wrapping_add_signed(w.offset);
                self.set_sys_reg(stack, v)?;
            } else {
                let v = self.x(w.base)?.wrapping_add_signed(w.offset);
                self.set_x(w.base, v)?;
            }
        }
        Ok(())
    }

    fn sys_reg(&self, reg: u16) -> Result<u64> {
        let mut v = 0;
        // SAFETY: called by the owning thread, valid out pointer.
        check("hv_vcpu_get_sys_reg", unsafe {
            hv_vcpu_get_sys_reg(self.id, reg, &mut v)
        })?;
        Ok(v)
    }

    fn set_sys_reg(&mut self, reg: u16, value: u64) -> Result<()> {
        // SAFETY: called by the owning thread.
        check("hv_vcpu_set_sys_reg", unsafe {
            hv_vcpu_set_sys_reg(self.id, reg, value)
        })
    }

    fn simd(&self, reg: u8) -> Result<[u8; 16]> {
        #[repr(align(16))]
        struct Aligned([u8; 16]);
        let mut v = Aligned([0; 16]);
        // SAFETY: called by the owning thread, valid and aligned out pointer.
        check("hv_vcpu_get_simd_fp_reg", unsafe {
            hv_vcpu_get_simd_fp_reg(self.id, reg as u32, &mut v.0)
        })?;
        Ok(v.0)
    }

    fn set_simd(&mut self, reg: u8, value: [u8; 16]) -> Result<()> {
        let r: u64;
        // SAFETY: called by the owning thread, with the C calling convention;
        // Rust has no stable way to declare a function that takes a vector.
        unsafe {
            std::arch::asm!(
                "blr {f}",
                f = in(reg) hv_vcpu_set_simd_fp_reg as *const () as usize,
                inlateout("x0") self.id => r,
                in("x1") reg as u64,
                in("v0") std::mem::transmute::<[u8; 16], std::arch::aarch64::uint8x16_t>(value),
                clobber_abi("C"),
            );
        }
        check("hv_vcpu_set_simd_fp_reg", r as HvReturn)
    }

    fn unhandled(&self, what: &str, ex: &HvException) -> VmmError {
        VmmError::Backend(format!(
            "{what} at pc {:#x}: esr {:#x}, address {:#x} (physical {:#x})",
            self.pc().unwrap_or(0),
            ex.syndrome,
            ex.virtual_address,
            ex.physical_address
        ))
    }

    fn skip_instruction(&mut self) -> Result<()> {
        let pc = self.pc()?;
        self.set_reg(HV_REG_PC, pc.wrapping_add(4))
    }

    fn reg(&self, reg: u32) -> Result<u64> {
        let mut v = 0;
        // SAFETY: called by the owning thread, valid out pointer.
        check("hv_vcpu_get_reg", unsafe {
            hv_vcpu_get_reg(self.id, reg, &mut v)
        })?;
        Ok(v)
    }

    fn set_reg(&mut self, reg: u32, value: u64) -> Result<()> {
        // SAFETY: called by the owning thread.
        check("hv_vcpu_set_reg", unsafe {
            hv_vcpu_set_reg(self.id, reg, value)
        })
    }
}

impl Drop for ArmVcpu<'_> {
    fn drop(&mut self) {
        let mut live = self.kick.vcpu.lock().unwrap_or_else(|e| e.into_inner());
        *live = None;
        // SAFETY: called by the owning thread; kickers no longer use the id.
        let r = unsafe { hv_vcpu_destroy(self.id) };
        if r != HV_SUCCESS {
            log::error!("hv_vcpu_destroy failed: {r:#010x}");
        }
    }
}

/// A device access, from the instruction specific syndrome of a data abort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DataAbort {
    write: bool,
    /// In bytes.
    size: u8,
    reg: u8,
    sign_extend: bool,
    /// The destination is an X register rather than a W one.
    wide: bool,
}

impl DataAbort {
    /// None if the processor did not describe the access (ISV clear): pairs,
    /// SIMD registers and addressing modes with writeback.
    fn decode(esr: u64) -> Option<Self> {
        let bit = |n: u32| esr >> n & 1 != 0;
        bit(24).then(|| DataAbort {
            write: bit(6),
            size: 1 << (esr >> 22 & 3),
            reg: (esr >> 16 & 31) as u8,
            sign_extend: bit(21),
            wide: bit(15),
        })
    }

    fn mask(&self) -> u64 {
        u64::MAX >> (64 - 8 * self.size as u32)
    }

    /// The value a load leaves in its register.
    fn extend(&self, value: u64) -> u64 {
        let mut v = value & self.mask();
        if self.sign_extend {
            let shift = 64 - 8 * self.size as u32;
            v = ((v << shift) as i64 >> shift) as u64;
        }
        if self.wide { v } else { v & 0xFFFF_FFFF }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATA_ABORT: u64 = 0x24 << 26 | 1 << 25;

    #[test]
    fn decodes_data_aborts() {
        // strb w3, [..]
        let a = DataAbort::decode(DATA_ABORT | 1 << 24 | 3 << 16 | 1 << 6).unwrap();
        assert_eq!((a.write, a.size, a.reg), (true, 1, 3));
        assert_eq!(a.mask(), 0xFF);
        // ldr x30, [..]
        let a = DataAbort::decode(DATA_ABORT | 1 << 24 | 3 << 22 | 30 << 16 | 1 << 15).unwrap();
        assert_eq!((a.write, a.size, a.reg), (false, 8, 30));
        assert_eq!(a.extend(u64::MAX), u64::MAX);
        // No syndrome.
        assert_eq!(DataAbort::decode(DATA_ABORT), None);
    }

    #[test]
    fn extends_loads() {
        let load = |size, sign_extend, wide| DataAbort {
            write: false,
            size,
            reg: 0,
            sign_extend,
            wide,
        };
        assert_eq!(load(1, false, false).extend(0x1FF), 0xFF); // ldrb
        assert_eq!(load(1, true, false).extend(0x80), 0xFFFF_FF80); // ldrsb w
        assert_eq!(load(2, true, true).extend(0x8000), 0xFFFF_FFFF_FFFF_8000); // ldrsh x
        assert_eq!(load(4, true, true).extend(0x7FFF_FFFF), 0x7FFF_FFFF); // ldrsw
    }

    #[test]
    fn rejects_misaligned_ram() {
        assert!(ArmMemory::new(0x4000_1000, HOST_PAGE).is_err());
        assert!(ArmMemory::new(0x4000_0000, 4096).is_err());
    }
}
