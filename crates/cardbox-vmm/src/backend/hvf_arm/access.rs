//! Loads and stores that the processor does not describe when they reach a
//! device: pairs, SIMD registers and addressing with writeback. The guest's
//! instruction is read and decoded here.

use crate::memory::GuestMemory;

/// Registers that tell how the guest's addresses are translated.
pub struct Translation {
    pub enabled: bool,
    pub tcr: u64,
    /// TTBR0_EL1 and TTBR1_EL1.
    pub tables: [u64; 2],
}

impl Translation {
    /// The physical address of `va`; None if it is not mapped.
    pub fn walk(&self, mem: &GuestMemory, va: u64) -> Option<u64> {
        const ADDRESS: u64 = 0xFFFF_FFFF_F000;
        if !self.enabled {
            return Some(va);
        }
        let high = va >> 55 & 1 != 0;
        let (size, granule) = if high {
            (self.tcr >> 16 & 63, self.tcr >> 30 & 3)
        } else {
            (self.tcr & 63, self.tcr >> 14 & 3)
        };
        // Bits of an address inside a page.
        let page: u32 = match (high, granule) {
            (false, 0) | (true, 2) => 12,
            (false, 2) | (true, 1) => 14,
            (false, 1) | (true, 3) => 16,
            _ => return None,
        };
        let bits = 64u32.checked_sub(size as u32).filter(|&b| b > page)?;
        let va = va & (u64::MAX >> (64 - bits));
        let per_level = page - 3;
        let mut left = (bits - page).div_ceil(per_level);
        // The first table may be smaller than a page.
        let mut table = self.tables[high as usize] & 0xFFFF_FFFF_FFE0;
        loop {
            left -= 1;
            let shift = page + left * per_level;
            let index = va >> shift & ((1 << per_level) - 1);
            let mut entry = [0; 8];
            if !mem.read(table + 8 * index, &mut entry) {
                return None;
            }
            let entry = u64::from_le_bytes(entry);
            let inside = (1 << shift) - 1;
            match (entry & 3, left) {
                (3, 0) | (1, 1..) => return Some(entry & ADDRESS & !inside | va & inside),
                (3, _) => table = entry & ADDRESS & !((1 << page) - 1),
                _ => return None,
            }
        }
    }
}

/// How a load or a store finds its address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Writeback {
    /// Base register, 31 being the stack pointer.
    pub base: u8,
    pub offset: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Access {
    pub write: bool,
    pub registers: [Option<u8>; 2],
    /// SIMD registers rather than general ones.
    pub simd: bool,
    /// Of each register, in bytes.
    pub size: u8,
    pub sign_extend: bool,
    /// A sign is extended to 64 bits rather than 32.
    pub wide: bool,
    pub writeback: Option<Writeback>,
}

impl Access {
    /// None for what is not a plain load or store.
    pub fn decode(instruction: u32) -> Option<Self> {
        let i = instruction;
        let field = |at: u32, bits: u32| i >> at & ((1 << bits) - 1);
        let simd = field(26, 1) != 0;
        let (first, base) = (field(0, 5) as u8, field(5, 5) as u8);
        let signed = |at: u32, bits: u32| ((field(at, bits) << (32 - bits)) as i32) >> (32 - bits);
        if i & 0x3A00_0000 == 0x2800_0000 {
            // Pairs: no temporal hint, post-index, offset, pre-index.
            let (opc, mode) = (field(30, 2), field(23, 2));
            let (size, sign_extend) = match (simd, opc) {
                (true, 0..=2) => (4 << opc, false),
                (false, 0) => (4, false),
                (false, 1) if field(22, 1) != 0 && mode != 0 => (4, true),
                (false, 2) => (8, false),
                _ => return None,
            };
            let offset = signed(15, 7) as i64 * size as i64;
            return Some(Access {
                write: field(22, 1) == 0,
                registers: [Some(first), Some(field(10, 5) as u8)],
                simd,
                size,
                sign_extend,
                wide: true,
                writeback: (mode & 1 != 0).then_some(Writeback { base, offset }),
            });
        }
        if i & 0x3A00_0000 != 0x3800_0000 {
            return None;
        }
        let writeback = if field(24, 1) != 0 {
            None // unsigned offset
        } else {
            match (field(21, 1), field(10, 2)) {
                (0, 0) | (1, 2) => None, // unscaled or register offset
                (0, 1 | 3) => Some(Writeback {
                    base,
                    offset: signed(12, 9) as i64,
                }),
                _ => return None, // atomic operations and others
            }
        };
        let (scale, opc) = (field(30, 2), field(22, 2));
        let (write, size, sign_extend, wide) = match (simd, scale, opc) {
            (true, _, 0 | 1) => (opc == 0, 1 << scale, false, true),
            (true, 0, _) => (opc == 2, 16, false, true),
            (false, _, 0 | 1) => (opc == 0, 1 << scale, false, true),
            (false, 0..=2, 2) => (false, 1 << scale, true, true),
            (false, 0 | 1, 3) => (false, 1 << scale, true, false),
            _ => return None, // prefetch
        };
        Some(Access {
            write,
            registers: [Some(first), None],
            simd,
            size,
            sign_extend,
            wide,
            writeback,
        })
    }

    /// The value a load leaves in a general register.
    pub fn extend(&self, value: u64) -> u64 {
        if !self.sign_extend {
            return value;
        }
        let shift = 64 - 8 * self.size as u32;
        let v = ((value << shift) as i64 >> shift) as u64;
        if self.wide { v } else { v & 0xFFFF_FFFF }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions() {
        let plain = |write, size| Access {
            write,
            registers: [Some(8), None],
            simd: false,
            size,
            sign_extend: false,
            wide: true,
            writeback: None,
        };
        let back = |base, offset| Some(Writeback { base, offset });
        // ldp x8, x9, [x0]
        let pair = Access {
            registers: [Some(8), Some(9)],
            ..plain(false, 8)
        };
        assert_eq!(Access::decode(0xA940_2408), Some(pair));
        // stp w8, w9, [x0, #-8]!
        let e = Access {
            write: true,
            size: 4,
            writeback: back(0, -8),
            ..pair
        };
        assert_eq!(Access::decode(0x29BF_2408), Some(e));
        // stp q8, q9, [x0], #32
        let e = Access {
            write: true,
            size: 16,
            simd: true,
            writeback: back(0, 32),
            ..pair
        };
        assert_eq!(Access::decode(0xAC81_2408), Some(e));
        // ldr x8, [x0], #8
        let e = Access {
            writeback: back(0, 8),
            ..plain(false, 8)
        };
        assert_eq!(Access::decode(0xF840_8408), Some(e));
        // str q8, [x0, #16]
        let e = Access {
            simd: true,
            ..plain(true, 16)
        };
        assert_eq!(Access::decode(0x3D80_0408), Some(e));
        // ldrsb w8, [x0, #1]!
        let e = Access {
            sign_extend: true,
            wide: false,
            writeback: back(0, 1),
            ..plain(false, 1)
        };
        assert_eq!(Access::decode(0x38C0_1C08), Some(e));
        assert_eq!(e.extend(0x80), 0xFFFF_FF80);
        // ldadd x8, x9, [x0]; add x8, x8, x9
        assert_eq!(Access::decode(0xF828_0009), None);
        assert_eq!(Access::decode(0x8B09_0108), None);
    }

    #[test]
    fn page_tables() {
        let mem = GuestMemory::new(1).unwrap();
        let put = |at: u64, v: u64| assert!(mem.write(at, &v.to_le_bytes()));
        // 4 KiB pages, 39 bits, in the high half: three levels.
        let high = Translation {
            enabled: true,
            tcr: 25 << 16 | 2 << 30 | 1 << 14,
            tables: [0, 0x1000 | 7 << 48],
        };
        let va = 0xFFFF_FF80_0000_0000 | 1 << 30 | 2 << 21 | 3 << 12 | 0x45;
        assert_eq!(high.walk(&mem, va), None);
        put(0x1008, 0x2003);
        put(0x2010, 0x3003);
        put(0x3018, 0x0060_0000_0000_7703);
        assert_eq!(high.walk(&mem, va), Some(0x7045));
        // A block of 2 MiB.
        put(0x2010, 0x4060_0701);
        assert_eq!(high.walk(&mem, va), Some(0x4060_3045));
        let off = Translation {
            enabled: false,
            ..high
        };
        assert_eq!(off.walk(&mem, 0x1234), Some(0x1234));
    }
}
