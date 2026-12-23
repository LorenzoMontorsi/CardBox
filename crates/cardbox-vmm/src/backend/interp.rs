//! Portable x86 interpreter: 16-bit real mode, 8086/80186 instruction set.
//!
//! It runs on every host (including Apple Silicon Macs, where hardware
//! virtualization cannot execute x86 code), and is the fallback when no
//! hypervisor is available. No FPU, no protected mode.

use super::{CpuExit, IoHandler, Kicker, Vcpu};
use crate::cpu::{BootState, Registers};
use crate::memory::GuestMemory;
use crate::{Result, VmmError};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const CF: u16 = 1 << 0;
const PF: u16 = 1 << 2;
const AF: u16 = 1 << 4;
const ZF: u16 = 1 << 6;
const SF: u16 = 1 << 7;
const TF: u16 = 1 << 8;
const IF: u16 = 1 << 9;
const DF: u16 = 1 << 10;
const OF: u16 = 1 << 11;

// General register indices (x86 encoding order).
const AX: usize = 0;
const CX: usize = 1;
const DX: usize = 2;
const BX: usize = 3;
const SP: usize = 4;
const BP: usize = 5;
const SI: usize = 6;
const DI: usize = 7;

// Segment register indices (x86 encoding order).
const ES: usize = 0;
const CS: usize = 1;
const SS: usize = 2;
const DS: usize = 3;

/// Addresses wrap at 1 MiB (A20 disabled), like an 8086.
const ADDR_MASK: u32 = 0xF_FFFF;

/// Instructions between checks of the stop flag.
const SLICE: u32 = 4096;

#[derive(Clone, Copy, Debug)]
enum Operand {
    Reg(usize),
    Mem { seg: usize, off: u16 },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rep {
    None,
    /// F3: REP / REPE
    Repe,
    /// F2: REPNE
    Repne,
}

pub struct Interpreter {
    mem: Arc<GuestMemory>,
    regs: [u16; 8],
    sregs: [u16; 4],
    ip: u16,
    flags: u16,
    stop: Arc<AtomicBool>,
    // Per-instruction decode state.
    start_ip: u16,
    seg_override: Option<usize>,
    rep: Rep,
}

enum Step {
    Continue,
    Exit(CpuExit),
}

impl Interpreter {
    pub fn new(mem: Arc<GuestMemory>) -> Self {
        Interpreter {
            mem,
            regs: [0; 8],
            // Reset vector F000:FFF0.
            sregs: [0, 0xF000, 0, 0],
            ip: 0xFFF0,
            flags: 0x0002,
            stop: Arc::new(AtomicBool::new(false)),
            start_ip: 0,
            seg_override: None,
            rep: Rep::None,
        }
    }

    // ---- memory -------------------------------------------------------

    fn linear(&self, seg: usize, off: u16) -> u64 {
        ((((self.sregs[seg] as u32) << 4) + off as u32) & ADDR_MASK) as u64
    }

    fn rb(&self, seg: usize, off: u16) -> u8 {
        self.mem.read_u8(self.linear(seg, off))
    }

    fn rw(&self, seg: usize, off: u16) -> u16 {
        u16::from_le_bytes([self.rb(seg, off), self.rb(seg, off.wrapping_add(1))])
    }

    fn wb(&self, seg: usize, off: u16, v: u8) {
        self.mem.write_u8(self.linear(seg, off), v);
    }

    fn ww(&self, seg: usize, off: u16, v: u16) {
        let [lo, hi] = v.to_le_bytes();
        self.wb(seg, off, lo);
        self.wb(seg, off.wrapping_add(1), hi);
    }

    fn fetch8(&mut self) -> u8 {
        let b = self.rb(CS, self.ip);
        self.ip = self.ip.wrapping_add(1);
        b
    }

    fn fetch16(&mut self) -> u16 {
        let lo = self.fetch8() as u16;
        lo | (self.fetch8() as u16) << 8
    }

    fn push(&mut self, v: u16) {
        self.regs[SP] = self.regs[SP].wrapping_sub(2);
        self.ww(SS, self.regs[SP], v);
    }

    fn pop(&mut self) -> u16 {
        let v = self.rw(SS, self.regs[SP]);
        self.regs[SP] = self.regs[SP].wrapping_add(2);
        v
    }

    // ---- registers and operands ----------------------------------------

    fn get_reg8(&self, r: usize) -> u8 {
        if r < 4 {
            self.regs[r] as u8
        } else {
            (self.regs[r - 4] >> 8) as u8
        }
    }

    fn set_reg8(&mut self, r: usize, v: u8) {
        if r < 4 {
            self.regs[r] = (self.regs[r] & 0xFF00) | v as u16;
        } else {
            self.regs[r - 4] = (self.regs[r - 4] & 0x00FF) | (v as u16) << 8;
        }
    }

    fn get_reg(&self, r: usize, w: bool) -> u32 {
        if w {
            self.regs[r] as u32
        } else {
            self.get_reg8(r) as u32
        }
    }

    fn set_reg(&mut self, r: usize, w: bool, v: u32) {
        if w {
            self.regs[r] = v as u16
        } else {
            self.set_reg8(r, v as u8)
        }
    }

    fn get(&self, op: Operand, w: bool) -> u32 {
        match op {
            Operand::Reg(r) => self.get_reg(r, w),
            Operand::Mem { seg, off } if w => self.rw(seg, off) as u32,
            Operand::Mem { seg, off } => self.rb(seg, off) as u32,
        }
    }

    fn set(&mut self, op: Operand, w: bool, v: u32) {
        match op {
            Operand::Reg(r) => self.set_reg(r, w, v),
            Operand::Mem { seg, off } if w => self.ww(seg, off, v as u16),
            Operand::Mem { seg, off } => self.wb(seg, off, v as u8),
        }
    }

    fn data_seg(&self, default: usize) -> usize {
        self.seg_override.unwrap_or(default)
    }

    /// Decodes a ModRM byte; returns (reg field, r/m operand).
    fn modrm(&mut self) -> (usize, Operand) {
        let b = self.fetch8();
        let md = b >> 6;
        let reg = ((b >> 3) & 7) as usize;
        let rm = (b & 7) as usize;
        if md == 3 {
            return (reg, Operand::Reg(rm));
        }
        let r = &self.regs;
        let (base, default_seg) = match rm {
            0 => (r[BX].wrapping_add(r[SI]), DS),
            1 => (r[BX].wrapping_add(r[DI]), DS),
            2 => (r[BP].wrapping_add(r[SI]), SS),
            3 => (r[BP].wrapping_add(r[DI]), SS),
            4 => (r[SI], DS),
            5 => (r[DI], DS),
            6 if md == 0 => (0, DS),
            6 => (r[BP], SS),
            _ => (r[BX], DS),
        };
        let disp = match md {
            0 if rm == 6 => self.fetch16(),
            0 => 0,
            1 => self.fetch8() as i8 as u16,
            _ => self.fetch16(),
        };
        let seg = self.data_seg(default_seg);
        (
            reg,
            Operand::Mem {
                seg,
                off: base.wrapping_add(disp),
            },
        )
    }

    // ---- flags ---------------------------------------------------------

    fn flag(&self, f: u16) -> bool {
        self.flags & f != 0
    }

    fn set_flag(&mut self, f: u16, on: bool) {
        if on {
            self.flags |= f
        } else {
            self.flags &= !f
        }
    }

    fn set_szp(&mut self, r: u32, w: bool) {
        let (mask, sign) = if w { (0xFFFF, 0x8000) } else { (0xFF, 0x80) };
        let r = r & mask;
        self.set_flag(ZF, r == 0);
        self.set_flag(SF, r & sign != 0);
        self.set_flag(PF, (r as u8).count_ones() % 2 == 0);
    }

    /// ADD OR ADC SBB AND SUB XOR CMP (op 0..=7). Returns the result;
    /// the caller decides whether to store it (CMP does not).
    fn alu(&mut self, op: u8, a: u32, b: u32, w: bool) -> u32 {
        let (mask, sign) = if w {
            (0xFFFFu32, 0x8000u32)
        } else {
            (0xFF, 0x80)
        };
        let carry = self.flag(CF) as u32;
        let r = match op {
            0 | 2 => {
                let c = if op == 2 { carry } else { 0 };
                let r = a + b + c;
                self.set_flag(CF, r > mask);
                self.set_flag(OF, (a ^ r) & (b ^ r) & sign != 0);
                self.set_flag(AF, (a ^ b ^ r) & 0x10 != 0);
                r
            }
            3 | 5 | 7 => {
                let c = if op == 3 { carry } else { 0 };
                let r = a.wrapping_sub(b).wrapping_sub(c);
                self.set_flag(CF, (b as u64 + c as u64) > a as u64);
                self.set_flag(OF, (a ^ b) & (a ^ r) & sign != 0);
                self.set_flag(AF, (a ^ b ^ r) & 0x10 != 0);
                r
            }
            _ => {
                let r = match op {
                    1 => a | b,
                    4 => a & b,
                    _ => a ^ b,
                };
                self.set_flag(CF, false);
                self.set_flag(OF, false);
                self.set_flag(AF, false);
                r
            }
        } & mask;
        self.set_szp(r, w);
        r
    }

    fn inc_dec(&mut self, v: u32, w: bool, dec: bool) -> u32 {
        let cf = self.flag(CF);
        let r = self.alu(if dec { 5 } else { 0 }, v, 1, w);
        self.set_flag(CF, cf);
        r
    }

    /// ROL ROR RCL RCR SHL SHR SAL SAR (op 0..=7).
    fn shift(&mut self, op: u8, v: u32, count: u8, w: bool) -> u32 {
        let count = (count & 0x1F) as u32;
        if count == 0 {
            return v;
        }
        let bits = if w { 16 } else { 8 };
        let mask = if w { 0xFFFF } else { 0xFF };
        let sign = 1u32 << (bits - 1);
        let mut r = v & mask;
        match op {
            0 => {
                for _ in 0..count {
                    let top = r & sign != 0;
                    r = ((r << 1) | top as u32) & mask;
                }
                self.set_flag(CF, r & 1 != 0);
                self.set_flag(OF, ((r & sign != 0) as u8 ^ (r & 1) as u8) != 0);
            }
            1 => {
                for _ in 0..count {
                    let low = r & 1;
                    r = (r >> 1) | (low << (bits - 1));
                }
                self.set_flag(CF, r & sign != 0);
                self.set_flag(OF, ((r ^ (r << 1)) & sign) != 0);
            }
            2 => {
                for _ in 0..count {
                    let top = r & sign != 0;
                    r = ((r << 1) | self.flag(CF) as u32) & mask;
                    self.set_flag(CF, top);
                }
                self.set_flag(OF, (r & sign != 0) ^ self.flag(CF));
            }
            3 => {
                for _ in 0..count {
                    let low = r & 1 != 0;
                    r = (r >> 1) | ((self.flag(CF) as u32) << (bits - 1));
                    self.set_flag(CF, low);
                }
                self.set_flag(OF, ((r ^ (r << 1)) & sign) != 0);
            }
            4 | 6 => {
                let wide = (r as u64) << count;
                self.set_flag(CF, count <= bits && (wide >> bits) & 1 != 0);
                r = (wide as u32) & mask;
                self.set_flag(OF, (r & sign != 0) ^ self.flag(CF));
                self.set_szp(r, w);
            }
            5 => {
                self.set_flag(CF, count <= bits && (r >> (count - 1)) & 1 != 0);
                self.set_flag(OF, v & sign != 0);
                r = if count >= bits { 0 } else { r >> count };
                self.set_szp(r, w);
            }
            _ => {
                let signed = if w {
                    r as u16 as i16 as i32
                } else {
                    r as u8 as i8 as i32
                };
                let c = count.min(bits);
                self.set_flag(CF, (signed >> (c - 1)) & 1 != 0);
                self.set_flag(OF, false);
                r = ((signed >> c) as u32) & mask;
                self.set_szp(r, w);
            }
        }
        r
    }

    fn condition(&self, cc: u8) -> bool {
        let r = match cc >> 1 {
            0 => self.flag(OF),
            1 => self.flag(CF),
            2 => self.flag(ZF),
            3 => self.flag(CF) || self.flag(ZF),
            4 => self.flag(SF),
            5 => self.flag(PF),
            6 => self.flag(SF) != self.flag(OF),
            _ => self.flag(ZF) || (self.flag(SF) != self.flag(OF)),
        };
        r ^ (cc & 1 != 0)
    }

    // ---- control transfer ------------------------------------------------

    fn jump_rel(&mut self, rel: i16) {
        self.ip = self.ip.wrapping_add(rel as u16);
    }

    /// Real-mode interrupt through the IVT at address 0.
    fn interrupt(&mut self, vector: u8) {
        self.push(self.flags);
        self.push(self.sregs[CS]);
        self.push(self.ip);
        self.set_flag(IF, false);
        self.set_flag(TF, false);
        let base = vector as u64 * 4;
        let rd = |a: u64| u16::from_le_bytes([self.mem.read_u8(a), self.mem.read_u8(a + 1)]);
        self.ip = rd(base);
        self.sregs[CS] = rd(base + 2);
    }

    fn unsupported(&self) -> VmmError {
        let bytes: Vec<String> = (0..6)
            .map(|i| format!("{:02x}", self.rb(CS, self.start_ip.wrapping_add(i))))
            .collect();
        VmmError::Unsupported {
            cs: self.sregs[CS],
            ip: self.start_ip,
            bytes: bytes.join(" "),
        }
    }

    // ---- string instructions ---------------------------------------------

    fn str_step(&self, w: bool) -> u16 {
        let n = if w { 2 } else { 1 };
        if self.flag(DF) {
            (n as u16).wrapping_neg()
        } else {
            n
        }
    }

    /// Runs one string instruction, honoring REP/REPE/REPNE prefixes.
    fn string_op(&mut self, io: &mut dyn IoHandler, op: u8) -> Step {
        let w = op & 1 != 0;
        loop {
            if self.rep != Rep::None && self.regs[CX] == 0 {
                break;
            }
            let d = self.str_step(w);
            let src = self.data_seg(DS);
            let mut compares = false;
            match op & 0xFE {
                0xA4 => {
                    let v = self.get(
                        Operand::Mem {
                            seg: src,
                            off: self.regs[SI],
                        },
                        w,
                    );
                    self.set(
                        Operand::Mem {
                            seg: ES,
                            off: self.regs[DI],
                        },
                        w,
                        v,
                    );
                    self.regs[SI] = self.regs[SI].wrapping_add(d);
                    self.regs[DI] = self.regs[DI].wrapping_add(d);
                }
                0xA6 => {
                    let a = self.get(
                        Operand::Mem {
                            seg: src,
                            off: self.regs[SI],
                        },
                        w,
                    );
                    let b = self.get(
                        Operand::Mem {
                            seg: ES,
                            off: self.regs[DI],
                        },
                        w,
                    );
                    self.alu(7, a, b, w);
                    self.regs[SI] = self.regs[SI].wrapping_add(d);
                    self.regs[DI] = self.regs[DI].wrapping_add(d);
                    compares = true;
                }
                0xAA => {
                    let v = self.get_reg(AX, w);
                    self.set(
                        Operand::Mem {
                            seg: ES,
                            off: self.regs[DI],
                        },
                        w,
                        v,
                    );
                    self.regs[DI] = self.regs[DI].wrapping_add(d);
                }
                0xAC => {
                    let v = self.get(
                        Operand::Mem {
                            seg: src,
                            off: self.regs[SI],
                        },
                        w,
                    );
                    self.set_reg(AX, w, v);
                    self.regs[SI] = self.regs[SI].wrapping_add(d);
                }
                0xAE => {
                    let a = self.get_reg(AX, w);
                    let b = self.get(
                        Operand::Mem {
                            seg: ES,
                            off: self.regs[DI],
                        },
                        w,
                    );
                    self.alu(7, a, b, w);
                    self.regs[DI] = self.regs[DI].wrapping_add(d);
                    compares = true;
                }
                0x6C => {
                    let v = io.io_in(self.regs[DX], if w { 2 } else { 1 });
                    self.set(
                        Operand::Mem {
                            seg: ES,
                            off: self.regs[DI],
                        },
                        w,
                        v,
                    );
                    self.regs[DI] = self.regs[DI].wrapping_add(d);
                }
                _ => {
                    // 0x6E OUTS
                    let v = self.get(
                        Operand::Mem {
                            seg: src,
                            off: self.regs[SI],
                        },
                        w,
                    );
                    io.io_out(self.regs[DX], if w { 2 } else { 1 }, v);
                    self.regs[SI] = self.regs[SI].wrapping_add(d);
                }
            }
            if self.rep == Rep::None {
                break;
            }
            self.regs[CX] = self.regs[CX].wrapping_sub(1);
            if compares && ((self.rep == Rep::Repe) != self.flag(ZF)) {
                break;
            }
            if matches!(op & 0xFE, 0x6C | 0x6E) && io.should_stop() {
                return Step::Exit(CpuExit::StopRequested);
            }
        }
        Step::Continue
    }

    // ---- main decoder ----------------------------------------------------

    fn step(&mut self, io: &mut dyn IoHandler) -> Result<Step> {
        self.start_ip = self.ip;
        self.seg_override = None;
        self.rep = Rep::None;
        let mut op = self.fetch8();
        // Prefixes.
        loop {
            match op {
                0x26 => self.seg_override = Some(ES),
                0x2E => self.seg_override = Some(CS),
                0x36 => self.seg_override = Some(SS),
                0x3E => self.seg_override = Some(DS),
                0xF0 => {}
                0xF2 => self.rep = Rep::Repne,
                0xF3 => self.rep = Rep::Repe,
                _ => break,
            }
            op = self.fetch8();
        }

        match op {
            // ALU r/m, reg, imm forms: 00-05, 08-0D, ..., 38-3D
            0x00..=0x3F if op & 7 < 6 => {
                let alu = op >> 3;
                let w = op & 1 != 0;
                match op & 7 {
                    0..=3 => {
                        let (reg, rm) = self.modrm();
                        let to_reg = op & 2 != 0;
                        let (a, b) = if to_reg {
                            (self.get_reg(reg, w), self.get(rm, w))
                        } else {
                            (self.get(rm, w), self.get_reg(reg, w))
                        };
                        let r = self.alu(alu, a, b, w);
                        if alu != 7 {
                            if to_reg {
                                self.set_reg(reg, w, r)
                            } else {
                                self.set(rm, w, r)
                            }
                        }
                    }
                    _ => {
                        let imm = if w {
                            self.fetch16() as u32
                        } else {
                            self.fetch8() as u32
                        };
                        let r = self.alu(alu, self.get_reg(AX, w), imm, w);
                        if alu != 7 {
                            self.set_reg(AX, w, r);
                        }
                    }
                }
            }
            0x06 | 0x0E | 0x16 | 0x1E => self.push(self.sregs[(op >> 3) as usize]),
            0x07 | 0x17 | 0x1F => {
                let v = self.pop();
                self.sregs[(op >> 3) as usize] = v;
            }
            0x40..=0x47 => {
                let r = (op & 7) as usize;
                let v = self.inc_dec(self.regs[r] as u32, true, false);
                self.regs[r] = v as u16;
            }
            0x48..=0x4F => {
                let r = (op & 7) as usize;
                let v = self.inc_dec(self.regs[r] as u32, true, true);
                self.regs[r] = v as u16;
            }
            0x50..=0x57 => {
                // PUSH SP pushes the new value on 8086, the old one on 186+.
                let v = self.regs[(op & 7) as usize];
                self.push(v);
            }
            0x58..=0x5F => {
                let v = self.pop();
                self.regs[(op & 7) as usize] = v;
            }
            0x60 => {
                let sp = self.regs[SP];
                for r in [AX, CX, DX, BX] {
                    self.push(self.regs[r]);
                }
                self.push(sp);
                for r in [BP, SI, DI] {
                    self.push(self.regs[r]);
                }
            }
            0x61 => {
                for r in [DI, SI, BP] {
                    self.regs[r] = self.pop();
                }
                self.pop();
                for r in [BX, DX, CX, AX] {
                    self.regs[r] = self.pop();
                }
            }
            0x68 => {
                let v = self.fetch16();
                self.push(v);
            }
            0x6A => {
                let v = self.fetch8() as i8 as u16;
                self.push(v);
            }
            0x69 | 0x6B => {
                let (reg, rm) = self.modrm();
                let a = self.get(rm, true) as u16 as i16 as i32;
                let b = if op == 0x69 {
                    self.fetch16() as i16 as i32
                } else {
                    self.fetch8() as i8 as i32
                };
                let r = a * b;
                self.regs[reg] = r as u16;
                let overflow = r != (r as i16) as i32;
                self.set_flag(CF, overflow);
                self.set_flag(OF, overflow);
            }
            0x6C..=0x6F => return Ok(self.string_op(io, op)),
            0x70..=0x7F => {
                let rel = self.fetch8() as i8 as i16;
                if self.condition(op & 0x0F) {
                    self.jump_rel(rel);
                }
            }
            0x80..=0x83 => {
                let w = op & 1 != 0;
                let (alu, rm) = self.modrm();
                let imm = match op {
                    0x81 => self.fetch16() as u32,
                    0x83 => self.fetch8() as i8 as i16 as u16 as u32,
                    _ => self.fetch8() as u32,
                };
                let r = self.alu(alu as u8, self.get(rm, w), imm, w);
                if alu != 7 {
                    self.set(rm, w, r);
                }
            }
            0x84 | 0x85 => {
                let w = op & 1 != 0;
                let (reg, rm) = self.modrm();
                self.alu(4, self.get(rm, w), self.get_reg(reg, w), w);
            }
            0x86 | 0x87 => {
                let w = op & 1 != 0;
                let (reg, rm) = self.modrm();
                let a = self.get(rm, w);
                let b = self.get_reg(reg, w);
                self.set(rm, w, b);
                self.set_reg(reg, w, a);
            }
            0x88..=0x8B => {
                let w = op & 1 != 0;
                let (reg, rm) = self.modrm();
                if op & 2 != 0 {
                    let v = self.get(rm, w);
                    self.set_reg(reg, w, v);
                } else {
                    let v = self.get_reg(reg, w);
                    self.set(rm, w, v);
                }
            }
            0x8C => {
                let (reg, rm) = self.modrm();
                let v = self.sregs[reg & 3] as u32;
                self.set(rm, true, v);
            }
            0x8D => {
                let (reg, rm) = self.modrm();
                match rm {
                    Operand::Mem { off, .. } => self.regs[reg] = off,
                    Operand::Reg(_) => return Err(self.unsupported()),
                }
            }
            0x8E => {
                let (reg, rm) = self.modrm();
                let v = self.get(rm, true) as u16;
                self.sregs[reg & 3] = v;
            }
            0x8F => {
                let (_, rm) = self.modrm();
                let v = self.pop();
                self.set(rm, true, v as u32);
            }
            0x90 => {}
            0x91..=0x97 => self.regs.swap(AX, (op & 7) as usize),
            0x98 => self.regs[AX] = self.regs[AX] as u8 as i8 as i16 as u16,
            0x99 => {
                self.regs[DX] = if self.regs[AX] & 0x8000 != 0 {
                    0xFFFF
                } else {
                    0
                }
            }
            0x9A => {
                let ip = self.fetch16();
                let cs = self.fetch16();
                self.push(self.sregs[CS]);
                self.push(self.ip);
                self.ip = ip;
                self.sregs[CS] = cs;
            }
            0x9B => {} // WAIT
            0x9C => self.push(self.flags | 0xF002),
            0x9D => {
                let v = self.pop();
                self.flags = (v & 0x0FD5) | 0x0002;
            }
            0x9E => {
                let ah = (self.regs[AX] >> 8) as u8 as u16;
                self.flags = (self.flags & 0xFF00) | (ah & 0xD5) | 0x02;
            }
            0x9F => self.set_reg8(4, (self.flags as u8 & 0xD5) | 0x02),
            0xA0..=0xA3 => {
                let w = op & 1 != 0;
                let off = self.fetch16();
                let m = Operand::Mem {
                    seg: self.data_seg(DS),
                    off,
                };
                if op & 2 == 0 {
                    let v = self.get(m, w);
                    self.set_reg(AX, w, v);
                } else {
                    let v = self.get_reg(AX, w);
                    self.set(m, w, v);
                }
            }
            0xA4..=0xA7 | 0xAA..=0xAF => return Ok(self.string_op(io, op)),
            0xA8 => {
                let imm = self.fetch8() as u32;
                self.alu(4, self.get_reg(AX, false), imm, false);
            }
            0xA9 => {
                let imm = self.fetch16() as u32;
                self.alu(4, self.get_reg(AX, true), imm, true);
            }
            0xB0..=0xB7 => {
                let v = self.fetch8();
                self.set_reg8((op & 7) as usize, v);
            }
            0xB8..=0xBF => {
                let v = self.fetch16();
                self.regs[(op & 7) as usize] = v;
            }
            0xC0 | 0xC1 | 0xD0..=0xD3 => {
                let w = op & 1 != 0;
                let (sub, rm) = self.modrm();
                let count = match op {
                    0xC0 | 0xC1 => self.fetch8(),
                    0xD0 | 0xD1 => 1,
                    _ => self.regs[CX] as u8,
                };
                let r = self.shift(sub as u8, self.get(rm, w), count, w);
                self.set(rm, w, r);
            }
            0xC2 => {
                let n = self.fetch16();
                self.ip = self.pop();
                self.regs[SP] = self.regs[SP].wrapping_add(n);
            }
            0xC3 => self.ip = self.pop(),
            0xC4 | 0xC5 => {
                let (reg, rm) = self.modrm();
                let Operand::Mem { seg, off } = rm else {
                    return Err(self.unsupported());
                };
                self.regs[reg] = self.rw(seg, off);
                let s = self.rw(seg, off.wrapping_add(2));
                self.sregs[if op == 0xC4 { ES } else { DS }] = s;
            }
            0xC6 => {
                let (_, rm) = self.modrm();
                let v = self.fetch8() as u32;
                self.set(rm, false, v);
            }
            0xC7 => {
                let (_, rm) = self.modrm();
                let v = self.fetch16() as u32;
                self.set(rm, true, v);
            }
            0xCA | 0xCB => {
                let n = if op == 0xCA { self.fetch16() } else { 0 };
                self.ip = self.pop();
                self.sregs[CS] = self.pop();
                self.regs[SP] = self.regs[SP].wrapping_add(n);
            }
            0xCC => self.interrupt(3),
            0xCD => {
                let v = self.fetch8();
                self.interrupt(v);
            }
            0xCE => {
                if self.flag(OF) {
                    self.interrupt(4);
                }
            }
            0xCF => {
                self.ip = self.pop();
                self.sregs[CS] = self.pop();
                self.flags = (self.pop() & 0x0FD5) | 0x0002;
            }
            0xD4 => {
                let base = self.fetch8();
                if base == 0 {
                    self.interrupt(0);
                } else {
                    let al = self.regs[AX] as u8;
                    self.regs[AX] = ((al / base) as u16) << 8 | (al % base) as u16;
                    self.set_szp(self.regs[AX] as u32 & 0xFF, false);
                }
            }
            0xD5 => {
                let base = self.fetch8();
                let al = self.regs[AX] as u8;
                let ah = (self.regs[AX] >> 8) as u8;
                self.regs[AX] = al.wrapping_add(ah.wrapping_mul(base)) as u16;
                self.set_szp(self.regs[AX] as u32, false);
            }
            0xD7 => {
                let off = self.regs[BX].wrapping_add(self.regs[AX] & 0xFF);
                let v = self.rb(self.data_seg(DS), off);
                self.set_reg8(0, v);
            }
            0xE0..=0xE3 => {
                let rel = self.fetch8() as i8 as i16;
                let take = if op == 0xE3 {
                    self.regs[CX] == 0
                } else {
                    self.regs[CX] = self.regs[CX].wrapping_sub(1);
                    let cx = self.regs[CX] != 0;
                    match op {
                        0xE0 => cx && !self.flag(ZF),
                        0xE1 => cx && self.flag(ZF),
                        _ => cx,
                    }
                };
                if take {
                    self.jump_rel(rel);
                }
            }
            0xE4 | 0xE5 | 0xEC | 0xED => {
                let w = op & 1 != 0;
                let port = if op < 0xE8 {
                    self.fetch8() as u16
                } else {
                    self.regs[DX]
                };
                let v = io.io_in(port, if w { 2 } else { 1 });
                self.set_reg(AX, w, v);
                if io.should_stop() {
                    return Ok(Step::Exit(CpuExit::StopRequested));
                }
            }
            0xE6 | 0xE7 | 0xEE | 0xEF => {
                let w = op & 1 != 0;
                let port = if op < 0xE8 {
                    self.fetch8() as u16
                } else {
                    self.regs[DX]
                };
                io.io_out(port, if w { 2 } else { 1 }, self.get_reg(AX, w));
                if io.should_stop() {
                    return Ok(Step::Exit(CpuExit::StopRequested));
                }
            }
            0xE8 => {
                let rel = self.fetch16() as i16;
                self.push(self.ip);
                self.jump_rel(rel);
            }
            0xE9 => {
                let rel = self.fetch16() as i16;
                self.jump_rel(rel);
            }
            0xEA => {
                let ip = self.fetch16();
                let cs = self.fetch16();
                self.ip = ip;
                self.sregs[CS] = cs;
            }
            0xEB => {
                let rel = self.fetch8() as i8 as i16;
                self.jump_rel(rel);
            }
            0xF4 => {
                if self.flag(IF) {
                    log::debug!("HLT with interrupts enabled; no interrupt sources, stopping");
                }
                return Ok(Step::Exit(CpuExit::Halted));
            }
            0xF5 => self.flags ^= CF,
            0xF6 | 0xF7 => return self.group3(op & 1 != 0),
            0xF8 => self.set_flag(CF, false),
            0xF9 => self.set_flag(CF, true),
            0xFA => self.set_flag(IF, false),
            0xFB => self.set_flag(IF, true),
            0xFC => self.set_flag(DF, false),
            0xFD => self.set_flag(DF, true),
            0xFE => {
                let (sub, rm) = self.modrm();
                match sub {
                    0 | 1 => {
                        let v = self.inc_dec(self.get(rm, false), false, sub == 1);
                        self.set(rm, false, v);
                    }
                    _ => return Err(self.unsupported()),
                }
            }
            0xFF => {
                let (sub, rm) = self.modrm();
                match sub {
                    0 | 1 => {
                        let v = self.inc_dec(self.get(rm, true), true, sub == 1);
                        self.set(rm, true, v);
                    }
                    2 => {
                        let target = self.get(rm, true) as u16;
                        self.push(self.ip);
                        self.ip = target;
                    }
                    3 | 5 => {
                        let Operand::Mem { seg, off } = rm else {
                            return Err(self.unsupported());
                        };
                        let ip = self.rw(seg, off);
                        let cs = self.rw(seg, off.wrapping_add(2));
                        if sub == 3 {
                            self.push(self.sregs[CS]);
                            self.push(self.ip);
                        }
                        self.ip = ip;
                        self.sregs[CS] = cs;
                    }
                    4 => self.ip = self.get(rm, true) as u16,
                    6 => {
                        let v = self.get(rm, true) as u16;
                        self.push(v);
                    }
                    _ => return Err(self.unsupported()),
                }
            }
            _ => return Err(self.unsupported()),
        }
        Ok(Step::Continue)
    }

    /// F6/F7: TEST NOT NEG MUL IMUL DIV IDIV.
    fn group3(&mut self, w: bool) -> Result<Step> {
        let (sub, rm) = self.modrm();
        let v = self.get(rm, w);
        match sub {
            0 | 1 => {
                let imm = if w {
                    self.fetch16() as u32
                } else {
                    self.fetch8() as u32
                };
                self.alu(4, v, imm, w);
            }
            2 => self.set(rm, w, !v),
            3 => {
                let r = self.alu(5, 0, v, w);
                self.set(rm, w, r);
                self.set_flag(CF, v != 0);
            }
            4 | 5 => {
                let (lo, hi, overflow) = if w {
                    let r = if sub == 4 {
                        self.regs[AX] as u32 * v
                    } else {
                        (self.regs[AX] as i16 as i32 * v as u16 as i16 as i32) as u32
                    };
                    let over = if sub == 4 {
                        r >> 16 != 0
                    } else {
                        r as i32 != r as i16 as i32
                    };
                    (r as u16, (r >> 16) as u16, over)
                } else {
                    let al = self.regs[AX] as u8;
                    let r = if sub == 4 {
                        al as u16 * v as u16
                    } else {
                        (al as i8 as i16 * v as u8 as i8 as i16) as u16
                    };
                    let over = if sub == 4 {
                        r >> 8 != 0
                    } else {
                        r as i16 != r as i8 as i16
                    };
                    (r, 0, over)
                };
                if w {
                    self.regs[AX] = lo;
                    self.regs[DX] = hi;
                } else {
                    self.regs[AX] = lo;
                }
                self.set_flag(CF, overflow);
                self.set_flag(OF, overflow);
            }
            _ => {
                let signed = sub == 7;
                if v == 0 {
                    self.interrupt(0);
                    return Ok(Step::Continue);
                }
                let ok = if w {
                    let n = (self.regs[DX] as u32) << 16 | self.regs[AX] as u32;
                    if signed {
                        let (n, d) = (n as i32 as i64, v as u16 as i16 as i64);
                        let (q, r) = (n / d, n % d);
                        (q >= i16::MIN as i64 && q <= i16::MAX as i64).then(|| (q as u16, r as u16))
                    } else {
                        let (q, r) = (n / v, n % v);
                        (q <= 0xFFFF).then(|| (q as u16, r as u16))
                    }
                    .map(|(q, r)| {
                        self.regs[AX] = q;
                        self.regs[DX] = r;
                    })
                } else {
                    let n = self.regs[AX] as u32;
                    if signed {
                        let (n, d) = (n as u16 as i16 as i32, v as u8 as i8 as i32);
                        let (q, r) = (n / d, n % d);
                        (q >= i8::MIN as i32 && q <= i8::MAX as i32).then(|| (q as u8, r as u8))
                    } else {
                        let (q, r) = (n / v, n % v);
                        (q <= 0xFF).then(|| (q as u8, r as u8))
                    }
                    .map(|(q, r)| self.regs[AX] = (r as u16) << 8 | q as u16)
                };
                if ok.is_none() {
                    self.interrupt(0);
                }
            }
        }
        Ok(Step::Continue)
    }
}

impl Vcpu for Interpreter {
    fn backend_name(&self) -> &'static str {
        "interpreter"
    }

    fn set_boot_state(&mut self, s: &BootState) -> Result<()> {
        if s.cs_base != (s.cs as u32) << 4 {
            return Err(VmmError::HwUnavailable(
                "booting from firmware needs hardware acceleration (the interpreter runs real mode only)".into(),
            ));
        }
        self.sregs = [s.es, s.cs, s.ss, s.ds];
        self.ip = s.ip;
        self.regs = [0; 8];
        self.regs[SP] = s.sp;
        self.regs[DX] = s.dx;
        self.flags = 0x0002;
        Ok(())
    }

    fn run(&mut self, io: &mut dyn IoHandler) -> Result<CpuExit> {
        loop {
            self.stop.store(false, Ordering::SeqCst);
            for i in 0..SLICE {
                if i % 64 == 0 && self.flag(IF) && io.interrupt_pending() {
                    if let Some(v) = io.acknowledge_interrupt() {
                        self.interrupt(v);
                    }
                }
                match self.step(io)? {
                    Step::Continue => {}
                    Step::Exit(CpuExit::Halted) if self.flag(IF) => {
                        io.wait_for_interrupt();
                        if io.should_stop() {
                            return Ok(CpuExit::StopRequested);
                        }
                        if let Some(v) = io.acknowledge_interrupt() {
                            self.interrupt(v);
                        }
                    }
                    Step::Exit(e) => return Ok(e),
                }
            }
            if io.should_stop() {
                return Ok(CpuExit::StopRequested);
            }
        }
    }

    fn registers(&mut self) -> Result<Registers> {
        let r = &self.regs;
        Ok(Registers {
            rax: r[AX] as u64,
            rbx: r[BX] as u64,
            rcx: r[CX] as u64,
            rdx: r[DX] as u64,
            rsi: r[SI] as u64,
            rdi: r[DI] as u64,
            rsp: r[SP] as u64,
            rbp: r[BP] as u64,
            rip: self.ip as u64,
            rflags: self.flags as u64,
            cs: self.sregs[CS],
            ds: self.sregs[DS],
            es: self.sregs[ES],
            ss: self.sregs[SS],
        })
    }

    fn kicker(&self) -> Kicker {
        let stop = self.stop.clone();
        Arc::new(move || stop.store(true, Ordering::SeqCst))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct TestIo {
        out: Vec<(u16, u32)>,
    }

    impl IoHandler for TestIo {
        fn io_in(&mut self, port: u16, _: u8) -> u32 {
            port as u32 & 0xFF
        }
        fn io_out(&mut self, port: u16, _: u8, value: u32) {
            self.out.push((port, value));
        }
        fn should_stop(&self) -> bool {
            false
        }
        fn mmio_read(&mut self, _: u64, data: &mut [u8]) {
            data.fill(0xFF);
        }
        fn mmio_write(&mut self, _: u64, _: &[u8]) {}
        fn interrupt_pending(&mut self) -> bool {
            false
        }
        fn acknowledge_interrupt(&mut self) -> Option<u8> {
            None
        }
        fn wait_for_interrupt(&mut self) {}
    }

    fn run(code: &[u8]) -> (Interpreter, TestIo) {
        let mem = Arc::new(GuestMemory::new(1).unwrap());
        mem.write(0x7C00, code);
        let mut cpu = Interpreter::new(mem);
        cpu.set_boot_state(&BootState::real_mode(0, 0x7C00, 0x7C00, 0))
            .unwrap();
        let mut io = TestIo::default();
        assert_eq!(cpu.run(&mut io).unwrap(), CpuExit::Halted);
        (cpu, io)
    }

    #[test]
    fn arithmetic_and_flags() {
        // mov ax,0xFFFF; add ax,1; (CF=1 ZF=1) ; adc bx,0 ; sub cx,1 (CF=1 SF=1); hlt
        let (c, _) = run(&[
            0xB8, 0xFF, 0xFF, 0x05, 0x01, 0x00, 0x83, 0xD3, 0x00, 0x83, 0xE9, 0x01, 0xF4,
        ]);
        assert_eq!(c.regs[AX], 0);
        assert_eq!(c.regs[BX], 1);
        assert_eq!(c.regs[CX], 0xFFFF);
        assert!(c.flag(CF) && c.flag(SF) && !c.flag(ZF));
    }

    #[test]
    fn loops_calls_and_memory() {
        // mov cx,5; xor ax,ax; l: add ax,cx; loop l; call f; hlt; f: mov [0x500],ax; ret
        let code = [
            0xB9, 0x05, 0x00, 0x31, 0xC0, 0x01, 0xC8, 0xE2, 0xFC, 0xE8, 0x01, 0x00, 0xF4, 0xA3,
            0x00, 0x05, 0xC3,
        ];
        let (c, _) = run(&code);
        assert_eq!(c.regs[AX], 15);
        assert_eq!(c.rw(DS, 0x500), 15);
        assert_eq!(c.regs[SP], 0x7C00);
    }

    #[test]
    fn string_ops_and_io() {
        // mov si,0x7C20; mov di,0x600; mov cx,3; rep movsb; mov dx,0x3F8; mov al,'A'; out dx,al; in al,0x42; hlt
        let mut code = vec![
            0xBE, 0x20, 0x7C, 0xBF, 0x00, 0x06, 0xB9, 0x03, 0x00, 0xF3, 0xA4, 0xBA, 0xF8, 0x03,
            0xB0, 0x41, 0xEE, 0xE4, 0x42, 0xF4,
        ];
        code.resize(0x20, 0x90);
        code.extend_from_slice(b"xyz");
        let (c, io) = run(&code);
        assert_eq!([c.rb(ES, 0x600), c.rb(ES, 0x601), c.rb(ES, 0x602)], *b"xyz");
        assert_eq!(c.regs[CX], 0);
        assert_eq!(io.out, vec![(0x3F8, 0x41)]);
        assert_eq!(c.regs[AX] & 0xFF, 0x42);
    }

    #[test]
    fn mul_div_shift() {
        // mov ax,300; mov bx,7; mul bx; div bx (ax=300); mov cl,2; shl ax,cl (1200); sar ax,1 (600); hlt
        let code = [
            0xB8, 0x2C, 0x01, 0xBB, 0x07, 0x00, 0xF7, 0xE3, 0xF7, 0xF3, 0xB1, 0x02, 0xD3, 0xE0,
            0xD1, 0xF8, 0xF4,
        ];
        let (c, _) = run(&code);
        assert_eq!(c.regs[AX], 600);
        assert_eq!(c.regs[DX], 0);
    }

    #[test]
    fn software_interrupt_and_iret() {
        // IVT[0x80] -> 0000:0x7C10 ; int 0x80; hlt ; handler at 0x10: mov bx,0x1234; iret
        let mut code = vec![0xCD, 0x80, 0xF4];
        code.resize(0x10, 0x90);
        code.extend_from_slice(&[0xBB, 0x34, 0x12, 0xCF]);
        let mem = Arc::new(GuestMemory::new(1).unwrap());
        mem.write(0x7C00, &code);
        mem.write(0x80 * 4, &[0x10, 0x7C, 0x00, 0x00]);
        let mut cpu = Interpreter::new(mem);
        cpu.set_boot_state(&BootState::real_mode(0, 0x7C00, 0x7C00, 0))
            .unwrap();
        assert_eq!(cpu.run(&mut TestIo::default()).unwrap(), CpuExit::Halted);
        assert_eq!(cpu.regs[BX], 0x1234);
        assert_eq!(cpu.regs[SP], 0x7C00);
    }

    #[test]
    fn unsupported_opcode_reports_location() {
        let mem = Arc::new(GuestMemory::new(1).unwrap());
        mem.write(0x7C00, &[0x0F, 0x0B]); // UD2
        let mut cpu = Interpreter::new(mem);
        cpu.set_boot_state(&BootState::real_mode(0, 0x7C00, 0, 0))
            .unwrap();
        let err = cpu.run(&mut TestIo::default()).unwrap_err().to_string();
        assert!(err.contains("0000:7c00") && err.contains("0f 0b"), "{err}");
    }
}
