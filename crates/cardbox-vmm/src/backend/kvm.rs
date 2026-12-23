//! Linux KVM backend.

use super::{CpuExit, IoHandler, Kicker, Vcpu};
use crate::cpu::{BootState, Registers};
use crate::memory::GuestMemory;
use crate::{Result, VmmError};
use kvm_bindings::{kvm_regs, kvm_segment, kvm_userspace_memory_region};
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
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

pub struct KvmVcpu {
    vcpu: VcpuFd,
    _vm: VmFd,
    _kvm: Kvm,
    _mem: Arc<GuestMemory>,
    /// pthread_t of the thread inside `run`, or 0. Locked while signalling
    /// so the thread cannot leave `run` (and possibly exit) mid-kick.
    thread: Arc<Mutex<u64>>,
}

fn err(what: &str, e: kvm_ioctls::Error) -> VmmError {
    VmmError::Backend(format!("{what}: {e}"))
}

enum Event {
    In { port: u16, len: usize },
    Out { port: u16, data: Vec<u8> },
    Exit(CpuExit),
    Interrupted,
}

impl KvmVcpu {
    pub fn new(mem: Arc<GuestMemory>) -> Result<Self> {
        probe().map_err(VmmError::HwUnavailable)?;
        let kvm = Kvm::new().map_err(|e| err("open /dev/kvm", e))?;
        let vm = kvm.create_vm().map_err(|e| err("KVM_CREATE_VM", e))?;
        let region = kvm_userspace_memory_region {
            slot: 0,
            flags: 0,
            guest_phys_addr: 0,
            memory_size: mem.size() as u64,
            userspace_addr: mem.host_ptr() as u64,
        };
        // SAFETY: the region stays valid while `_mem` is alive, which is at
        // least as long as the VM.
        unsafe { vm.set_user_memory_region(region) }
            .map_err(|e| err("KVM_SET_USER_MEMORY_REGION", e))?;
        let vcpu = vm.create_vcpu(0).map_err(|e| err("KVM_CREATE_VCPU", e))?;
        install_kick_handler();
        Ok(KvmVcpu {
            vcpu,
            _vm: vm,
            _kvm: kvm,
            _mem: mem,
            thread: Arc::new(Mutex::new(0)),
        })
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
            Ok(VcpuExit::Shutdown) => Event::Exit(CpuExit::Shutdown),
            Ok(VcpuExit::MmioRead(addr, _)) | Ok(VcpuExit::MmioWrite(addr, _)) => {
                return Err(VmmError::Backend(format!(
                    "guest accessed unmapped memory at {addr:#x}; MMIO devices are not emulated yet"
                )));
            }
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

    fn run_loop(&mut self, io: &mut dyn IoHandler) -> Result<CpuExit> {
        loop {
            if io.should_stop() {
                return Ok(CpuExit::StopRequested);
            }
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
                Event::Exit(e) => return Ok(e),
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
