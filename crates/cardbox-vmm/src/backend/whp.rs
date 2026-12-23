//! Windows Hypervisor Platform backend.
//!
//! `winhvplatform.dll` is loaded at run time so that CardBox still starts
//! (and falls back to the interpreter) on systems where the optional
//! "Windows Hypervisor Platform" feature is not installed.

#![allow(non_upper_case_globals)]

use super::{CpuExit, IoHandler, Kicker, Vcpu};
use crate::cpu::{BootState, Registers};
use crate::memory::GuestMemory;
use crate::{Result, VmmError};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use windows::Win32::System::Hypervisor::*;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{HRESULT, s, w};

type PartitionHandle = WHV_PARTITION_HANDLE;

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
}

fn api() -> std::result::Result<&'static Api, String> {
    static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let lib = LoadLibraryW(w!("winhvplatform.dll")).map_err(|_| {
            "winhvplatform.dll not found: enable the \"Windows Hypervisor Platform\" feature"
                .to_string()
        })?;
        macro_rules! load {
            ($name:literal) => {
                std::mem::transmute(
                    GetProcAddress(lib, s!($name)).ok_or_else(|| format!("missing {}", $name))?,
                )
            };
        }
        Ok(Api {
            GetCapability: load!("WHvGetCapability"),
            CreatePartition: load!("WHvCreatePartition"),
            SetupPartition: load!("WHvSetupPartition"),
            DeletePartition: load!("WHvDeletePartition"),
            SetPartitionProperty: load!("WHvSetPartitionProperty"),
            MapGpaRange: load!("WHvMapGpaRange"),
            CreateVirtualProcessor: load!("WHvCreateVirtualProcessor"),
            DeleteVirtualProcessor: load!("WHvDeleteVirtualProcessor"),
            RunVirtualProcessor: load!("WHvRunVirtualProcessor"),
            CancelRunVirtualProcessor: load!("WHvCancelRunVirtualProcessor"),
            GetVirtualProcessorRegisters: load!("WHvGetVirtualProcessorRegisters"),
            SetVirtualProcessorRegisters: load!("WHvSetVirtualProcessorRegisters"),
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
    cancel_requested: AtomicBool,
}

unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

pub struct WhpVcpu {
    api: &'static Api,
    shared: Arc<Shared>,
    mem: Arc<GuestMemory>,
}

const VP: u32 = 0;

static PARTITION_LIVE: AtomicBool = AtomicBool::new(false);

impl WhpVcpu {
    pub fn new(mem: Arc<GuestMemory>) -> Result<Self> {
        probe().map_err(VmmError::HwUnavailable)?;
        let api = api().map_err(VmmError::HwUnavailable)?;
        // WHP allows only one live partition per process: a second one fails
        // in WHvMapGpaRange with "another partition with the same name
        // already exists". CardBox therefore runs one VM per process, like
        // VirtualBox does.
        if PARTITION_LIVE.swap(true, Ordering::SeqCst) {
            return Err(VmmError::HwUnavailable(
                "another WHP virtual machine is already running in this process (one per process)"
                    .into(),
            ));
        }
        let r = Self::create(api, mem);
        if r.is_err() {
            PARTITION_LIVE.store(false, Ordering::SeqCst);
        }
        r
    }

    fn create(api: &'static Api, mem: Arc<GuestMemory>) -> Result<Self> {
        let mut part = PartitionHandle::default();
        unsafe {
            check("WHvCreatePartition", (api.CreatePartition)(&mut part))?;
            let cleanup = |e| {
                let _ = (api.DeletePartition)(part);
                e
            };
            let count: u32 = 1;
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
            check("WHvSetupPartition", (api.SetupPartition)(part)).map_err(cleanup)?;
            let flags = WHV_MAP_GPA_RANGE_FLAGS(
                WHvMapGpaRangeFlagRead.0 | WHvMapGpaRangeFlagWrite.0 | WHvMapGpaRangeFlagExecute.0,
            );
            check(
                "WHvMapGpaRange",
                (api.MapGpaRange)(
                    part,
                    mem.host_ptr() as *const c_void,
                    0,
                    mem.size() as u64,
                    flags,
                ),
            )
            .map_err(cleanup)?;
            check(
                "WHvCreateVirtualProcessor",
                (api.CreateVirtualProcessor)(part, VP, 0),
            )
            .map_err(cleanup)?;
        }
        Ok(WhpVcpu {
            api,
            shared: Arc::new(Shared {
                alive: Mutex::new(true),
                partition: part,
                cancel_requested: AtomicBool::new(false),
            }),
            mem,
        })
    }

    fn part(&self) -> PartitionHandle {
        self.shared.partition
    }

    fn get_regs(&self, names: &[WHV_REGISTER_NAME]) -> Result<Vec<WHV_REGISTER_VALUE>> {
        let mut vals = vec![WHV_REGISTER_VALUE::default(); names.len()];
        check("WHvGetVirtualProcessorRegisters", unsafe {
            (self.api.GetVirtualProcessorRegisters)(
                self.part(),
                VP,
                names.as_ptr(),
                names.len() as u32,
                vals.as_mut_ptr(),
            )
        })?;
        Ok(vals)
    }

    fn set_regs(&self, names: &[WHV_REGISTER_NAME], vals: &[WHV_REGISTER_VALUE]) -> Result<()> {
        check("WHvSetVirtualProcessorRegisters", unsafe {
            (self.api.SetVirtualProcessorRegisters)(
                self.part(),
                VP,
                names.as_ptr(),
                names.len() as u32,
                vals.as_ptr(),
            )
        })
    }

    fn reg64(v: u64) -> WHV_REGISTER_VALUE {
        WHV_REGISTER_VALUE { Reg64: v }
    }

    fn real_mode_segment(selector: u16, code: bool) -> WHV_REGISTER_VALUE {
        WHV_REGISTER_VALUE {
            Segment: WHV_X64_SEGMENT_REGISTER {
                Base: (selector as u64) << 4,
                Limit: 0xFFFF,
                Selector: selector,
                Anonymous: WHV_X64_SEGMENT_REGISTER_0 {
                    Attributes: if code { 0x9B } else { 0x93 },
                },
            },
        }
    }

    /// Port I/O exit: performs the access and advances RIP.
    fn handle_io(&mut self, ctx: &WHV_RUN_VP_EXIT_CONTEXT, io: &mut dyn IoHandler) -> Result<()> {
        let acc = unsafe { ctx.Anonymous.IoPortAccess };
        let info = unsafe { acc.AccessInfo.AsUINT32 };
        let is_write = info & 1 != 0;
        let size = ((info >> 1) & 7) as u8;
        let string = info & (1 << 4) != 0;
        let rep = info & (1 << 5) != 0;
        let port = acc.PortNumber;
        let next_rip = ctx.VpContext.Rip + (ctx.VpContext._bitfield & 0x0F) as u64;
        let mask = crate::devices::size_mask(size) as u64;

        if !string {
            if is_write {
                io.io_out(port, size, (acc.Rax & mask) as u32);
                self.set_regs(&[WHvX64RegisterRip], &[Self::reg64(next_rip)])
            } else {
                let v = io.io_in(port, size) as u64 & mask;
                let rax = (acc.Rax & !mask) | v;
                self.set_regs(
                    &[WHvX64RegisterRip, WHvX64RegisterRax],
                    &[Self::reg64(next_rip), Self::reg64(rax)],
                )
            }
        } else {
            self.string_io(ctx, &acc, port, size, is_write, rep, next_rip, io)
        }
    }

    /// INS/OUTS, possibly with REP. Addresses are translated as
    /// segment base + offset, which is exact for real mode and for
    /// protected mode without paging.
    #[allow(clippy::too_many_arguments)]
    fn string_io(
        &mut self,
        ctx: &WHV_RUN_VP_EXIT_CONTEXT,
        acc: &WHV_X64_IO_PORT_ACCESS_CONTEXT,
        port: u16,
        size: u8,
        is_write: bool,
        rep: bool,
        next_rip: u64,
        io: &mut dyn IoHandler,
    ) -> Result<()> {
        let cs_attr = unsafe { ctx.VpContext.Cs.Anonymous.Attributes };
        let addr_mask: u64 = if cs_attr & (1 << 14) != 0 {
            0xFFFF_FFFF
        } else {
            0xFFFF
        };
        // Address-size override prefix flips 16 <-> 32 bit.
        let prefixes = &acc.InstructionBytes[..acc.InstructionByteCount.min(16) as usize];
        let addr_mask = if prefixes.contains(&0x67) {
            addr_mask ^ 0xFFFF_0000
        } else {
            addr_mask
        };
        // OUTS honours segment overrides; INS always uses ES.
        let src_base = prefixes
            .iter()
            .find_map(|b| match b {
                0x26 => Some(acc.Es.Base),
                0x2E => Some(ctx.VpContext.Cs.Base),
                0x36 | 0x64 | 0x65 => None, // SS/FS/GS: rare, fall back to DS
                0x3E => Some(acc.Ds.Base),
                _ => None,
            })
            .unwrap_or(acc.Ds.Base);
        let step = if ctx.VpContext.Rflags & (1 << 10) != 0 {
            (size as u64).wrapping_neg()
        } else {
            size as u64
        };
        let mut count = if rep { acc.Rcx & addr_mask } else { 1 };
        let (mut rsi, mut rdi) = (acc.Rsi, acc.Rdi);
        let upd = |reg: u64, d: u64| (reg & !addr_mask) | (reg.wrapping_add(d) & addr_mask);
        while count > 0 {
            let mut buf = [0u8; 4];
            let b = &mut buf[..size as usize];
            if is_write {
                self.mem.read(src_base + (rsi & addr_mask), b);
                io.io_out(port, size, u32::from_le_bytes(buf));
                rsi = upd(rsi, step);
            } else {
                let v = io.io_in(port, size).to_le_bytes();
                self.mem
                    .write(acc.Es.Base + (rdi & addr_mask), &v[..size as usize]);
                rdi = upd(rdi, step);
            }
            count -= 1;
            if io.should_stop() {
                break;
            }
        }
        let rcx = if rep {
            (acc.Rcx & !addr_mask) | count
        } else {
            acc.Rcx
        };
        // If stopped mid-REP, leave RIP on the instruction so it would resume.
        let rip = if rep && count > 0 {
            ctx.VpContext.Rip
        } else {
            next_rip
        };
        self.set_regs(
            &[
                WHvX64RegisterRip,
                WHvX64RegisterRcx,
                WHvX64RegisterRsi,
                WHvX64RegisterRdi,
            ],
            &[
                Self::reg64(rip),
                Self::reg64(rcx),
                Self::reg64(rsi),
                Self::reg64(rdi),
            ],
        )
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
        let vals = [
            Self::real_mode_segment(s.cs, true),
            Self::real_mode_segment(s.ds, false),
            Self::real_mode_segment(s.es, false),
            Self::real_mode_segment(s.ss, false),
            Self::real_mode_segment(0, false),
            Self::real_mode_segment(0, false),
            Self::reg64(s.ip as u64),
            Self::reg64(s.sp as u64),
            Self::reg64(s.dx as u64),
            Self::reg64(0x2),
        ];
        self.set_regs(&names, &vals)
    }

    fn run(&mut self, io: &mut dyn IoHandler) -> Result<CpuExit> {
        loop {
            if io.should_stop() {
                return Ok(CpuExit::StopRequested);
            }
            let mut ctx = WHV_RUN_VP_EXIT_CONTEXT::default();
            check("WHvRunVirtualProcessor", unsafe {
                (self.api.RunVirtualProcessor)(
                    self.part(),
                    VP,
                    &mut ctx as *mut _ as *mut c_void,
                    std::mem::size_of::<WHV_RUN_VP_EXIT_CONTEXT>() as u32,
                )
            })?;
            match ctx.ExitReason {
                WHvRunVpExitReasonX64IoPortAccess => {
                    self.handle_io(&ctx, io)?;
                    if io.should_stop() {
                        return Ok(CpuExit::StopRequested);
                    }
                }
                WHvRunVpExitReasonX64Halt => return Ok(CpuExit::Halted),
                WHvRunVpExitReasonCanceled => {
                    self.shared.cancel_requested.store(false, Ordering::SeqCst);
                }
                WHvRunVpExitReasonUnrecoverableException => return Ok(CpuExit::Shutdown),
                WHvRunVpExitReasonMemoryAccess => {
                    let m = unsafe { ctx.Anonymous.MemoryAccess };
                    return Err(VmmError::Backend(format!(
                        "guest accessed unmapped memory at {:#x} (rip {:#x}); MMIO devices are not emulated yet",
                        m.Gpa, ctx.VpContext.Rip
                    )));
                }
                other => {
                    return Err(VmmError::Backend(format!(
                        "unhandled exit reason {} at rip {:#x}",
                        other.0, ctx.VpContext.Rip
                    )));
                }
            }
        }
    }

    fn registers(&mut self) -> Result<Registers> {
        let names = [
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
        ];
        let v = self.get_regs(&names)?;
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

    fn kicker(&self) -> Kicker {
        let shared = self.shared.clone();
        let api = self.api;
        Arc::new(move || {
            let alive = shared.alive.lock().unwrap();
            if *alive {
                shared.cancel_requested.store(true, Ordering::SeqCst);
                unsafe {
                    let _ = (api.CancelRunVirtualProcessor)(shared.partition, VP, 0);
                }
            }
        })
    }
}

impl Drop for WhpVcpu {
    fn drop(&mut self) {
        let mut alive = self.shared.alive.lock().unwrap();
        *alive = false;
        unsafe {
            let _ = (self.api.DeleteVirtualProcessor)(self.part(), VP);
            let _ = (self.api.DeletePartition)(self.part());
        }
        PARTITION_LIVE.store(false, Ordering::SeqCst);
    }
}
