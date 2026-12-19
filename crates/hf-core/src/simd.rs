//! AArch64 floating point and Advanced SIMD (NEON).
//!
//! Vector instructions are decoded into a few generic shapes that keep the raw
//! `U`/`opcode`/`size` fields; the executor runs a per-element loop and picks
//! the operation from those fields. Floating point follows Arm semantics where
//! they differ from the host (default NaN, NaN propagation order, signed-zero
//! min/max, saturating float-to-int conversion).
//!
//! Not yet supported: half precision, fixed-point scalar conversions,
//! saturating shifts by register, crypto.

use std::ops::{Add, Div, Mul, Neg, Sub};

use crate::bits::{bit, bits, sext};

/// Carry-less (polynomial over GF(2)) product of two 64-bit values.
fn clmul(a: u64, b: u64) -> u128 {
    let mut r = 0u128;
    for i in 0..64 {
        if b >> i & 1 != 0 {
            r ^= (a as u128) << i;
        }
    }
    r
}
use crate::decode::{extend_of, Extend, Index};
use crate::machine::{Fault, Machine};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModKind {
    Movi,
    Mvni,
    Orr,
    Bic,
}

/// `size` for SIMD&FP register loads/stores is log2 bytes: 0=B .. 3=D, 4=Q.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimdOp {
    LdSt { size: u8, load: bool, rt: u8, rn: u8, off: i64, idx: Index },
    LdStReg { size: u8, load: bool, rt: u8, rn: u8, rm: u8, ext: Extend, amt: u8 },
    LdrLit { size: u8, rt: u8, off: i64 },
    Ldp { size: u8, load: bool, rt: u8, rt2: u8, rn: u8, off: i64, idx: Index },
    /// LD1-LD4/ST1-ST4 (multiple structures). `rm` = 31 with `post` means "post-increment by size".
    LdStMulti { q: bool, load: bool, size: u8, rpt: u8, selem: u8, rt: u8, rn: u8, rm: u8, post: bool },
    /// LD1-LD4/ST1-ST4 (single structure) and LD1R-LD4R (`replicate`).
    LdStSingle { q: bool, load: bool, size: u8, selem: u8, index: u8, replicate: bool, rt: u8, rn: u8, rm: u8, post: bool },

    /// Scalar FP. `ft`: 0 = single (f32), 1 = double (f64).
    Fp1 { ft: u8, op: u8, rd: u8, rn: u8 },
    Fp2 { ft: u8, op: u8, rd: u8, rn: u8, rm: u8 },
    Fp3 { ft: u8, op: u8, rd: u8, rn: u8, rm: u8, ra: u8 },
    FpCmp { ft: u8, zero: bool, rn: u8, rm: u8 },
    FpCcmp { ft: u8, rn: u8, rm: u8, nzcv: u8, cond: u8 },
    FpCsel { ft: u8, rd: u8, rn: u8, rm: u8, cond: u8 },
    FpImm { rd: u8, bits: u64 },
    /// FP -> integer. `rmode`: 0 nearest-even, 1 +inf, 2 -inf, 3 zero, 4 nearest-away.
    /// `fbits` > 0 selects the fixed-point form (value scaled by 2^fbits first).
    FpToInt { ft: u8, sf: bool, signed: bool, rmode: u8, fbits: u8, rd: u8, rn: u8 },
    IntToFp { ft: u8, sf: bool, signed: bool, fbits: u8, rd: u8, rn: u8 },
    /// FMOV between FP and general registers. `kind`: 0 = W/S, 1 = X/D, 2 = X/V.D[1].
    FmovToGen { kind: u8, rd: u8, rn: u8 },
    FmovFromGen { kind: u8, rd: u8, rn: u8 },

    /// Vector (or `scalar`) "three same" / "two-register misc".
    V3 { q: bool, u: bool, size: u8, opc: u8, scalar: bool, rd: u8, rn: u8, rm: u8 },
    V2 { q: bool, u: bool, size: u8, opc: u8, scalar: bool, rd: u8, rn: u8 },
    VAcross { q: bool, u: bool, size: u8, opc: u8, rd: u8, rn: u8 },
    /// Scalar pairwise (ADDP Dd, Vn.2D; FADDP Sd, Vn.2S; ...).
    VPairScalar { u: bool, size: u8, opc: u8, rd: u8, rn: u8 },
    VCopy { q: bool, op: bool, imm5: u8, imm4: u8, scalar: bool, rd: u8, rn: u8 },
    VModImm { q: bool, kind: ModKind, imm: u64, rd: u8 },
    /// Shift by immediate. `esz` from immh; `immhb` = immh:immb.
    VShift { q: bool, u: bool, esz: u8, immhb: u8, opc: u8, scalar: bool, rd: u8, rn: u8 },
    VPerm { q: bool, size: u8, opc: u8, rd: u8, rn: u8, rm: u8 },
    VExt { q: bool, imm4: u8, rd: u8, rn: u8, rm: u8 },
    VTbl { q: bool, len: u8, tbx: bool, rd: u8, rn: u8, rm: u8 },
    V3Diff { q: bool, u: bool, size: u8, opc: u8, rd: u8, rn: u8, rm: u8 },
    VElem { q: bool, u: bool, size: u8, opc: u8, scalar: bool, index: u8, rd: u8, rn: u8, rm: u8 },
}

// ------------------------------------------------------------------ decode

/// Arm `VFPExpandImm` for FMOV (immediate).
fn fp_imm(imm8: u32, double: bool) -> u64 {
    let s = (imm8 >> 7) as u64 & 1;
    let b6 = (imm8 >> 6) as u64 & 1;
    let hi = (imm8 >> 4) as u64 & 3;
    let lo = imm8 as u64 & 15;
    if double {
        s << 63 | (b6 ^ 1) << 62 | (if b6 == 1 { 0xff } else { 0 }) << 54 | hi << 52 | lo << 48
    } else {
        s << 31 | (b6 ^ 1) << 30 | (if b6 == 1 { 0x1f } else { 0 }) << 25 | hi << 23 | lo << 19
    }
}

/// Arm `AdvSIMDExpandImm`, returning the 64-bit pattern.
fn simd_imm(op: bool, cmode: u32, imm8: u64) -> u64 {
    let r32 = |v: u64| v | v << 32;
    let r16 = |v: u64| r32(v | v << 16);
    match cmode >> 1 {
        0 => r32(imm8),
        1 => r32(imm8 << 8),
        2 => r32(imm8 << 16),
        3 => r32(imm8 << 24),
        4 => r16(imm8),
        5 => r16(imm8 << 8),
        6 => {
            if cmode & 1 == 0 {
                r32(imm8 << 8 | 0xff)
            } else {
                r32(imm8 << 16 | 0xffff)
            }
        }
        _ => match (cmode & 1, op) {
            (0, false) => r16(imm8 | imm8 << 8),
            (0, true) => (0..8).fold(0, |acc, k| acc | if imm8 >> k & 1 == 1 { 0xff << (8 * k) } else { 0 }),
            (_, false) => r32(fp_imm(imm8 as u32, false)),
            (_, true) => fp_imm(imm8 as u32, true),
        },
    }
}

pub fn decode(i: u32) -> Option<SimdOp> {
    use SimdOp::*;
    let rd = (i & 31) as u8;
    let rn = bits(i, 9, 5) as u8;
    let rm = bits(i, 20, 16) as u8;
    let q = bit(i, 30);
    let u = bit(i, 29);
    let size = bits(i, 23, 22) as u8;

    // ---------------- loads and stores of SIMD&FP registers ----------------
    if i & 0x3F00_0000 == 0x1C00_0000 {
        let size = [2, 3, 4].get(bits(i, 31, 30) as usize).copied()?;
        return Some(LdrLit { size, rt: rd, off: sext(bits(i, 23, 5) as u64, 19) << 2 });
    }
    if i & 0x3E00_0000 == 0x2C00_0000 {
        let size = [2u8, 3, 4].get(bits(i, 31, 30) as usize).copied()?;
        let idx = match bits(i, 24, 23) {
            1 => Index::Post,
            3 => Index::Pre,
            _ => Index::Offset,
        };
        let off = sext(bits(i, 21, 15) as u64, 7) << size;
        return Some(Ldp { size, load: bit(i, 22), rt: rd, rt2: bits(i, 14, 10) as u8, rn, off, idx });
    }
    let fsize = || -> Option<u8> {
        let s = bits(i, 31, 30) as u8;
        if bit(i, 23) {
            (s == 0).then_some(4)
        } else {
            Some(s)
        }
    };
    if i & 0x3F00_0000 == 0x3D00_0000 {
        let size = fsize()?;
        let off = (bits(i, 21, 10) as i64) << size;
        return Some(LdSt { size, load: bit(i, 22), rt: rd, rn, off, idx: Index::Offset });
    }
    if i & 0x3F20_0000 == 0x3C00_0000 {
        let size = fsize()?;
        let idx = match bits(i, 11, 10) {
            0 => Index::Offset,
            1 => Index::Post,
            3 => Index::Pre,
            _ => return None,
        };
        return Some(LdSt { size, load: bit(i, 22), rt: rd, rn, off: sext(bits(i, 20, 12) as u64, 9), idx });
    }
    if i & 0x3F20_0C00 == 0x3C20_0800 {
        let size = fsize()?;
        let option = bits(i, 15, 13);
        if option & 2 == 0 {
            return None;
        }
        let amt = if bit(i, 12) { size } else { 0 };
        return Some(LdStReg { size, load: bit(i, 22), rt: rd, rn, rm, ext: extend_of(option), amt });
    }
    if i & 0xBFBF_0000 == 0x0C00_0000 || i & 0xBFA0_0000 == 0x0C80_0000 {
        let (rpt, selem) = match bits(i, 15, 12) {
            0 => (1, 4),
            2 => (4, 1),
            4 => (1, 3),
            6 => (3, 1),
            7 => (1, 1),
            8 => (1, 2),
            10 => (2, 1),
            _ => return None,
        };
        let size = bits(i, 11, 10) as u8;
        if size == 3 && !q && selem > 1 {
            return None;
        }
        return Some(LdStMulti { q, load: bit(i, 22), size, rpt, selem, rt: rd, rn, rm, post: bit(i, 23) });
    }
    if i & 0xBF9F_0000 == 0x0D00_0000 || i & 0xBF80_0000 == 0x0D80_0000 {
        let load = bit(i, 22);
        let opcode = bits(i, 15, 13);
        let s = bit(i, 12) as u8;
        let sz = bits(i, 11, 10) as u8;
        let selem = (((opcode & 1) << 1) | bit(i, 21) as u32) as u8 + 1;
        let (size, index, replicate) = match opcode >> 1 {
            3 if load && s == 0 => (sz, 0, true),
            0 => (0, (q as u8) << 3 | s << 2 | sz, false),
            1 if sz & 1 == 0 => (1, (q as u8) << 2 | s << 1 | sz >> 1, false),
            2 if sz == 0 => (2, (q as u8) << 1 | s, false),
            2 if sz == 1 && s == 0 => (3, q as u8, false),
            _ => return None,
        };
        return Some(LdStSingle { q, load, size, selem, index, replicate, rt: rd, rn, rm, post: bit(i, 23) });
    }

    // ---------------- scalar floating point ----------------
    let ft = match size {
        0 => 0u8,
        1 => 1,
        _ => 9, // half precision / reserved
    };
    if i & 0x7F20_FC00 == 0x1E20_0000 {
        let sf = bit(i, 31);
        let (rmode, opc) = (bits(i, 20, 19) as u8, bits(i, 18, 16));
        return match (size, rmode, opc) {
            (2, 1, 6) if sf => Some(FmovToGen { kind: 2, rd, rn }),
            (2, 1, 7) if sf => Some(FmovFromGen { kind: 2, rd, rn }),
            (0 | 1, 0, 6) if sf == (ft == 1) => Some(FmovToGen { kind: ft, rd, rn }),
            (0 | 1, 0, 7) if sf == (ft == 1) => Some(FmovFromGen { kind: ft, rd, rn }),
            (0 | 1, r, 0 | 1) => Some(FpToInt { ft, sf, signed: opc == 0, rmode: r, fbits: 0, rd, rn }),
            (0 | 1, 0, 4 | 5) => Some(FpToInt { ft, sf, signed: opc == 4, rmode: 4, fbits: 0, rd, rn }),
            (0 | 1, 0, 2 | 3) => Some(IntToFp { ft, sf, signed: opc == 2, fbits: 0, rd, rn }),
            _ => None,
        };
    }
    // Fixed-point conversions: SCVTF/UCVTF (rmode 00) and FCVTZS/FCVTZU (rmode 11).
    if i & 0x7F20_0000 == 0x1E00_0000 && ft < 2 {
        let sf = bit(i, 31);
        let scale = bits(i, 15, 10);
        if !sf && scale < 32 {
            return None;
        }
        let fbits = (64 - scale) as u8;
        return match (bits(i, 20, 19), bits(i, 18, 16)) {
            (0, o @ (2 | 3)) => Some(IntToFp { ft, sf, signed: o == 2, fbits, rd, rn }),
            (3, o @ (0 | 1)) => Some(FpToInt { ft, sf, signed: o == 0, rmode: 3, fbits, rd, rn }),
            _ => None,
        };
    }
    if i & 0xFF00_0000 == 0x1E00_0000 && ft < 2 && bit(i, 21) {
        if i & 0x7C00 == 0x4000 {
            let op = bits(i, 20, 15) as u8;
            return match op {
                0..=3 | 8..=12 | 14 | 15 => Some(Fp1 { ft, op, rd, rn }),
                4 | 5 if (op - 4) != ft => Some(Fp1 { ft, op, rd, rn }),
                _ => None,
            };
        }
        if i & 0xFC07 == 0x2000 {
            return Some(FpCmp { ft, zero: bit(i, 3), rn, rm });
        }
        if i & 0x1FE0 == 0x1000 {
            return Some(FpImm { rd, bits: fp_imm(bits(i, 20, 13), ft == 1) });
        }
        let cond = bits(i, 15, 12) as u8;
        return match bits(i, 11, 10) {
            1 => Some(FpCcmp { ft, rn, rm, nzcv: (i & 15) as u8, cond }),
            2 if cond <= 8 => Some(Fp2 { ft, op: cond, rd, rn, rm }),
            3 => Some(FpCsel { ft, rd, rn, rm, cond }),
            _ => None,
        };
    }
    if i & 0xFF00_0000 == 0x1F00_0000 && ft < 2 {
        let op = (bit(i, 21) as u8) << 1 | bit(i, 15) as u8;
        return Some(Fp3 { ft, op, rd, rn, rm, ra: bits(i, 14, 10) as u8 });
    }

    // ---------------- Advanced SIMD ----------------
    let opc5 = bits(i, 15, 11) as u8;
    let opc_misc = bits(i, 16, 12) as u8;
    if i & 0x9F20_0400 == 0x0E20_0400 {
        return Some(V3 { q, u, size, opc: opc5, scalar: false, rd, rn, rm });
    }
    if i & 0xDF20_0400 == 0x5E20_0400 {
        return Some(V3 { q: false, u, size, opc: opc5, scalar: true, rd, rn, rm });
    }
    if i & 0x9F3E_0C00 == 0x0E20_0800 {
        return Some(V2 { q, u, size, opc: opc_misc, scalar: false, rd, rn });
    }
    if i & 0xDF3E_0C00 == 0x5E20_0800 {
        return Some(V2 { q: false, u, size, opc: opc_misc, scalar: true, rd, rn });
    }
    if i & 0x9F3E_0C00 == 0x0E30_0800 {
        return Some(VAcross { q, u, size, opc: opc_misc, rd, rn });
    }
    if i & 0xDF3E_0C00 == 0x5E30_0800 {
        return Some(VPairScalar { u, size, opc: opc_misc, rd, rn });
    }
    if i & 0x9FE0_8400 == 0x0E00_0400 {
        let imm5 = bits(i, 20, 16) as u8;
        if imm5 & 15 == 0 {
            return None;
        }
        return Some(VCopy { q, op: u, imm5, imm4: bits(i, 14, 11) as u8, scalar: false, rd, rn });
    }
    if i & 0xFFE0_FC00 == 0x5E00_0400 {
        let imm5 = bits(i, 20, 16) as u8;
        if imm5 & 15 == 0 {
            return None;
        }
        return Some(VCopy { q: false, op: false, imm5, imm4: 0, scalar: true, rd, rn });
    }
    if i & 0xBF20_8C00 == 0x0E00_0800 {
        return Some(VPerm { q, size, opc: bits(i, 14, 12) as u8, rd, rn, rm });
    }
    if i & 0xBFE0_8400 == 0x2E00_0000 {
        return Some(VExt { q, imm4: bits(i, 14, 11) as u8, rd, rn, rm });
    }
    if i & 0xBFE0_8C00 == 0x0E00_0000 {
        return Some(VTbl { q, len: bits(i, 14, 13) as u8, tbx: bit(i, 12), rd, rn, rm });
    }
    if i & 0x9F20_0C00 == 0x0E20_0000 {
        return Some(V3Diff { q, u, size, opc: bits(i, 15, 12) as u8, rd, rn, rm });
    }
    if i & 0x9FF8_0400 == 0x0F00_0400 {
        let (op, cmode) = (u, bits(i, 15, 12));
        let imm8 = (bits(i, 18, 16) << 5 | bits(i, 9, 5)) as u64;
        let kind = match (op, cmode) {
            (false, c) if c < 12 && c & 1 == 1 => ModKind::Orr,
            (true, c) if c < 12 && c & 1 == 1 => ModKind::Bic,
            (true, c) if c < 14 => ModKind::Mvni,
            (true, 15) if !q => return None,
            _ => ModKind::Movi,
        };
        return Some(VModImm { q, kind, imm: simd_imm(op, cmode, imm8), rd });
    }
    let shift_imm = |scalar: bool| {
        let immh = bits(i, 22, 19);
        let esz = (31 - immh.leading_zeros()) as u8;
        if (!q && !scalar && esz == 3) || (scalar && esz != 3 && !matches!(bits(i, 15, 11), 0b10010 | 0b11100 | 0b11111)) {
            return None;
        }
        Some(VShift { q, u, esz, immhb: bits(i, 22, 16) as u8, opc: opc5, scalar, rd, rn })
    };
    if i & 0x9F80_0400 == 0x0F00_0400 && bits(i, 22, 19) != 0 {
        return shift_imm(false);
    }
    if i & 0xDF80_0400 == 0x5F00_0400 && bits(i, 22, 19) != 0 {
        return shift_imm(true);
    }
    let by_elem = |scalar: bool| {
        let (h, l, m) = (bit(i, 11) as u8, bit(i, 21) as u8, bit(i, 20) as u8);
        let (index, rm) = match size {
            1 => (h << 2 | l << 1 | m, rm & 15),
            2 => (h << 1 | l, rm),
            3 if l == 0 => (h, rm),
            _ => return None,
        };
        Some(VElem { q, u, size, opc: bits(i, 15, 12) as u8, scalar, index, rd, rn, rm })
    };
    if i & 0x9F00_0400 == 0x0F00_0000 {
        return by_elem(false);
    }
    if i & 0xDF00_0400 == 0x5F00_0000 {
        return by_elem(true);
    }
    None
}

// ------------------------------------------------------------------ float helpers

trait Fl: Copy + PartialEq + PartialOrd + Add<Output = Self> + Sub<Output = Self> + Mul<Output = Self> + Div<Output = Self> + Neg<Output = Self> {
    const DNAN: u64;
    const QBIT: u64;
    const SIGN: u64;
    fn fb(b: u64) -> Self;
    fn tb(self) -> u64;
    fn nan(self) -> bool;
    fn sqrt_(self) -> Self;
    /// `self * b + c`, fused.
    fn fma_(self, b: Self, c: Self) -> Self;
    fn rnd(self, mode: u8) -> Self;
    fn to_int(self, bits: u32, signed: bool) -> u64;
    fn from_int(v: u64, bits: u32, signed: bool) -> Self;
    fn c(v: f64) -> Self;
    fn is_inf(self) -> bool;
    fn is_zero(self) -> bool;
}

macro_rules! impl_fl {
    ($t:ty, $u:ty, $dnan:expr, $q:expr, $sign:expr) => {
        impl Fl for $t {
            const DNAN: u64 = $dnan;
            const QBIT: u64 = $q;
            const SIGN: u64 = $sign;
            fn fb(b: u64) -> Self {
                <$t>::from_bits(b as $u)
            }
            fn tb(self) -> u64 {
                self.to_bits() as u64
            }
            fn nan(self) -> bool {
                self.is_nan()
            }
            fn sqrt_(self) -> Self {
                self.sqrt()
            }
            fn fma_(self, b: Self, c: Self) -> Self {
                self.mul_add(b, c)
            }
            fn rnd(self, mode: u8) -> Self {
                match mode {
                    0 => self.round_ties_even(),
                    1 => self.ceil(),
                    2 => self.floor(),
                    3 => self.trunc(),
                    _ => self.round(),
                }
            }
            fn to_int(self, bits: u32, signed: bool) -> u64 {
                // `as` saturates and maps NaN to 0, exactly like FCVTZS/FCVTZU.
                match (bits, signed) {
                    (32, true) => self as i32 as u32 as u64,
                    (32, false) => self as u32 as u64,
                    (64, true) => self as i64 as u64,
                    _ => self as u64,
                }
            }
            fn from_int(v: u64, bits: u32, signed: bool) -> Self {
                match (bits, signed) {
                    (32, true) => v as u32 as i32 as $t,
                    (32, false) => v as u32 as $t,
                    (64, true) => v as i64 as $t,
                    _ => v as $t,
                }
            }
            fn c(v: f64) -> Self {
                v as $t
            }
            fn is_inf(self) -> bool {
                self.is_infinite()
            }
            fn is_zero(self) -> bool {
                self == 0.0
            }
        }
    };
}
impl_fl!(f32, u32, 0x7FC0_0000, 0x0040_0000, 0x8000_0000);
impl_fl!(f64, u64, 0x7FF8_0000_0000_0000, 0x0008_0000_0000_0000, 0x8000_0000_0000_0000);

/// Run `$body` with `$T` bound to f32 (`ft == 0`) or f64.
macro_rules! with_ft {
    ($ft:expr, $T:ident => $body:expr) => {
        if $ft == 0 {
            type $T = f32;
            $body
        } else {
            type $T = f64;
            $body
        }
    };
}

fn snan<T: Fl>(x: T) -> bool {
    x.nan() && x.tb() & T::QBIT == 0
}
fn quiet<T: Fl>(x: T) -> T {
    T::fb(x.tb() | T::QBIT)
}
fn dn(fpcr: u64) -> bool {
    fpcr >> 25 & 1 == 1
}
/// Arm NaN propagation for 1-3 operands, in Arm's priority order.
fn prop<T: Fl>(fpcr: u64, ops: &[T]) -> Option<T> {
    let r = ops.iter().find(|x| snan(**x)).map(|x| quiet(*x)).or_else(|| ops.iter().find(|x| x.nan()).copied())?;
    Some(if dn(fpcr) { T::fb(T::DNAN) } else { r })
}
/// A NaN produced from non-NaN inputs (inf - inf, 0 * inf, ...) is the default NaN.
///
/// The test goes through `black_box`: Rust/LLVM consider all NaN bit patterns
/// interchangeable, and without it the optimizer deletes this replacement
/// (leaving the host's NaN, which on x86 is negative: 0xfff8...).
fn fix<T: Fl>(r: T) -> T {
    if std::hint::black_box(r).nan() {
        T::fb(T::DNAN)
    } else {
        r
    }
}
fn fabs<T: Fl>(x: T) -> T {
    T::fb(x.tb() & !T::SIGN)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FOp {
    Mul,
    Div,
    Add,
    Sub,
    Max,
    Min,
    MaxNm,
    MinNm,
    NMul,
    Abd,
    MulX,
    Recps,
    Rsqrts,
}

impl FOp {
    fn from_fp2(op: u8) -> FOp {
        [FOp::Mul, FOp::Div, FOp::Add, FOp::Sub, FOp::Max, FOp::Min, FOp::MaxNm, FOp::MinNm, FOp::NMul][op as usize]
    }
}

fn fbin<T: Fl>(fpcr: u64, op: FOp, a: T, b: T) -> T {
    use FOp::*;
    if matches!(op, MaxNm | MinNm) && a.nan() != b.nan() && !snan(a) && !snan(b) {
        return if a.nan() { b } else { a };
    }
    if let Some(n) = prop(fpcr, &[a, b]) {
        return n;
    }
    let inf_zero = (a.is_inf() && b.is_zero()) || (a.is_zero() && b.is_inf());
    let r = match op {
        Add => a + b,
        Sub => a - b,
        Mul => a * b,
        Div => a / b,
        NMul => -(a * b),
        Abd => fabs(a - b),
        MulX if inf_zero => T::fb(T::c(2.0).tb() | ((a.tb() ^ b.tb()) & T::SIGN)),
        MulX => a * b,
        Recps if inf_zero => T::c(2.0),
        Recps => (-a).fma_(b, T::c(2.0)),
        Rsqrts if inf_zero => T::c(1.5),
        Rsqrts => (-a).fma_(b, T::c(3.0)) / T::c(2.0),
        Max | MaxNm if a == b => T::fb(a.tb() & b.tb()),
        Min | MinNm if a == b => T::fb(a.tb() | b.tb()),
        Max | MaxNm => if a > b { a } else { b },
        Min | MinNm => if a < b { a } else { b },
    };
    fix(r)
}

/// `acc + a * b`, fused, with Arm NaN handling.
fn ffma<T: Fl>(fpcr: u64, acc: T, a: T, b: T) -> T {
    if let Some(n) = prop(fpcr, &[acc, a, b]) {
        return n;
    }
    fix(a.fma_(b, acc))
}

fn fsqrt<T: Fl>(fpcr: u64, a: T) -> T {
    prop(fpcr, &[a]).unwrap_or_else(|| fix(a.sqrt_()))
}

fn fround<T: Fl>(fpcr: u64, a: T, mode: u8) -> T {
    prop(fpcr, &[a]).unwrap_or_else(|| a.rnd(mode))
}

/// Rounding mode from FPCR.RMode, as our 0..3 codes (they match Arm's).
fn fpcr_mode(fpcr: u64) -> u8 {
    (fpcr >> 22 & 3) as u8
}

/// FCMP flags: N Z C V.
fn fcmp_flags<T: Fl>(a: T, b: T) -> [bool; 4] {
    if a.nan() || b.nan() {
        [false, false, true, true]
    } else if a == b {
        [false, true, true, false]
    } else if a < b {
        [true, false, false, false]
    } else {
        [false, false, true, false]
    }
}

/// Convert between single and double precision (Arm NaN conversion rules).
fn fcvt(fpcr: u64, bits: u64, to_double: bool) -> u64 {
    if to_double {
        let x = f32::from_bits(bits as u32);
        if x.is_nan() {
            if dn(fpcr) {
                return f64::DNAN;
            }
            let b = bits as u32 as u64;
            return (b >> 31) << 63 | 0x7FF8_0000_0000_0000 | (b & 0x3F_FFFF) << 29;
        }
        (x as f64).to_bits()
    } else {
        let x = f64::from_bits(bits);
        if x.is_nan() {
            if dn(fpcr) {
                return f32::DNAN;
            }
            return (bits >> 63) << 31 | 0x7FC0_0000 | (bits >> 29 & 0x3F_FFFF);
        }
        (x as f32).to_bits() as u64
    }
}

// ------------------------------------------------------------------ element helpers

#[inline(always)]
fn emask(esz: u8) -> u64 {
    if esz >= 3 {
        u64::MAX
    } else {
        (1u64 << (8 << esz)) - 1
    }
}
#[inline(always)]
fn elem(v: u128, esz: u8, i: usize) -> u64 {
    (v >> (i * (8 << esz))) as u64 & emask(esz)
}
#[inline(always)]
fn set_elem(v: &mut u128, esz: u8, i: usize, x: u64) {
    let sh = i * (8 << esz);
    let m = (emask(esz) as u128) << sh;
    *v = (*v & !m) | (((x & emask(esz)) as u128) << sh);
}
#[inline(always)]
fn sx(x: u64, esz: u8) -> i64 {
    sext(x, 8 << esz)
}
fn lanes(q: bool, esz: u8) -> usize {
    (if q { 16 } else { 8 }) >> esz
}
fn low64(v: u128) -> u128 {
    v & u64::MAX as u128
}
fn sat_s(v: i128, esz: u8) -> u64 {
    let b = 8 << esz;
    let (lo, hi) = (-(1i128 << (b - 1)), (1i128 << (b - 1)) - 1);
    v.clamp(lo, hi) as u64 & emask(esz)
}
fn sat_u(v: i128, esz: u8) -> u64 {
    v.clamp(0, emask(esz) as i128) as u64
}

/// Integer "three same" element operation. `None` = unsupported encoding.
fn v3_int(u: bool, opc: u8, esz: u8, a: u64, b: u64, d: u64) -> Option<u64> {
    let (sa, sb) = (sx(a, esz) as i128, sx(b, esz) as i128);
    let (ua, ub) = (a as i128, b as i128);
    let (x, y) = if u { (ua, ub) } else { (sa, sb) };
    let all = |c: bool| if c { u64::MAX } else { 0 };
    let bitsz = 8u32 << esz;
    Some(match (u, opc) {
        (_, 0b00000) => ((x + y) >> 1) as u64,
        (_, 0b00010) => ((x + y + 1) >> 1) as u64,
        (_, 0b00100) => ((x - y) >> 1) as u64,
        (false, 0b00001) => sat_s(x + y, esz),
        (true, 0b00001) => sat_u(x + y, esz),
        (false, 0b00101) => sat_s(x - y, esz),
        (true, 0b00101) => sat_u(x - y, esz),
        (_, 0b00110) => all(x > y),
        (_, 0b00111) => all(x >= y),
        (_, 0b01000) => {
            let sh = b as u8 as i8 as i32;
            if sh >= 0 {
                if sh as u32 >= bitsz { 0 } else { a << sh }
            } else {
                let s = (-sh) as u32;
                if u {
                    if s >= bitsz { 0 } else { a >> s }
                } else {
                    (sa >> s.min(127)) as u64
                }
            }
        }
        (_, 0b01100) => x.max(y) as u64,
        (_, 0b01101) => x.min(y) as u64,
        (_, 0b01110) => (x - y).unsigned_abs() as u64,
        (_, 0b01111) => d.wrapping_add((x - y).unsigned_abs() as u64),
        (false, 0b10000) => a.wrapping_add(b),
        (true, 0b10000) => a.wrapping_sub(b),
        (false, 0b10001) => all(a & b != 0),
        (true, 0b10001) => all(a == b),
        (false, 0b10010) => d.wrapping_add(a.wrapping_mul(b)),
        (true, 0b10010) => d.wrapping_sub(a.wrapping_mul(b)),
        (false, 0b10011) => a.wrapping_mul(b),
        (true, 0b10011) if esz == 0 => (0..8).fold(0u64, |acc, k| if b >> k & 1 == 1 { acc ^ (a << k) } else { acc }),
        (_, 0b10100) => x.max(y) as u64,
        (_, 0b10101) => x.min(y) as u64,
        (false, 0b10111) => a.wrapping_add(b),
        _ => return None,
    })
}

/// FP "three same" element operation; `a1` is size<1>.
#[allow(clippy::too_many_arguments)]
fn v3_fp(u: bool, a1: bool, opc: u8, esz: u8, a: u64, b: u64, d: u64, fpcr: u64) -> Option<u64> {
    with_ft!(esz - 2, T => {
        let (x, y, acc) = (T::fb(a), T::fb(b), T::fb(d));
        let all = |c: bool| if c { u64::MAX } else { 0 };
        let r: T = match (u, a1, opc) {
            (_, false, 0b11000) => fbin(fpcr, FOp::MaxNm, x, y),
            (_, true, 0b11000) => fbin(fpcr, FOp::MinNm, x, y),
            (false, false, 0b11001) => ffma(fpcr, acc, x, y),
            (false, true, 0b11001) => ffma(fpcr, acc, -x, y),
            (_, false, 0b11010) => fbin(fpcr, FOp::Add, x, y),
            (false, true, 0b11010) => fbin(fpcr, FOp::Sub, x, y),
            (true, true, 0b11010) => fbin(fpcr, FOp::Abd, x, y),
            (false, false, 0b11011) => fbin(fpcr, FOp::MulX, x, y),
            (true, false, 0b11011) => fbin(fpcr, FOp::Mul, x, y),
            (false, false, 0b11100) => return Some(all(x == y)),
            (true, false, 0b11100) => return Some(all(x >= y)),
            (true, true, 0b11100) => return Some(all(x > y)),
            (true, false, 0b11101) => return Some(all(fabs(x) >= fabs(y))),
            (true, true, 0b11101) => return Some(all(fabs(x) > fabs(y))),
            (_, false, 0b11110) => fbin(fpcr, FOp::Max, x, y),
            (_, true, 0b11110) => fbin(fpcr, FOp::Min, x, y),
            (false, false, 0b11111) => fbin(fpcr, FOp::Recps, x, y),
            (false, true, 0b11111) => fbin(fpcr, FOp::Rsqrts, x, y),
            (true, false, 0b11111) => fbin(fpcr, FOp::Div, x, y),
            _ => return None,
        };
        Some(r.tb())
    })
}

fn is_fp_pairwise(u: bool, size: u8, opc: u8) -> bool {
    u && (opc == 0b11000 || opc == 0b11110 || (opc == 0b11010 && size >> 1 == 0))
}

/// Integer two-register-misc element operation.
fn v2_int(u: bool, opc: u8, esz: u8, a: u64) -> Option<u64> {
    let s = sx(a, esz);
    let all = |c: bool| if c { u64::MAX } else { 0 };
    let bitsz = 8u32 << esz;
    Some(match (u, opc) {
        (false, 0b00101) if esz == 0 => a.count_ones() as u64,
        (true, 0b00100) => (a << (64 - bitsz)).leading_zeros().min(bitsz) as u64,
        (false, 0b00100) => {
            let v = if s < 0 { !(s as u64) } else { s as u64 };
            ((v << (64 - bitsz)).leading_zeros().min(bitsz) - 1) as u64
        }
        (false, 0b01000) => all(s > 0),
        (true, 0b01000) => all(s >= 0),
        (false, 0b01001) => all(s == 0),
        (true, 0b01001) => all(s <= 0),
        (false, 0b01010) => all(s < 0),
        (false, 0b01011) => s.unsigned_abs(),
        (true, 0b01011) => (s as u64).wrapping_neg(),
        _ => return None,
    })
}

/// FP two-register-misc element operation.
fn v2_fp(u: bool, a1: bool, opc: u8, esz: u8, a: u64, fpcr: u64) -> Option<u64> {
    let bitsz = 8u32 << esz;
    with_ft!(esz - 2, T => {
        let x = T::fb(a);
        let all = |c: bool| if c { u64::MAX } else { 0 };
        let z = T::c(0.0);
        let to_int = |mode: u8| x.rnd(mode).to_int(bitsz, !u);
        Some(match (u, a1, opc) {
            (false, true, 0b01100) => all(x > z),
            (true, true, 0b01100) => all(x >= z),
            (false, true, 0b01101) => all(x == z),
            (true, true, 0b01101) => all(x <= z),
            (false, true, 0b01110) => all(x < z),
            (false, true, 0b01111) => fabs(x).tb(),
            (true, true, 0b01111) => (x.tb() ^ T::SIGN) & emask(esz),
            (true, true, 0b11111) => fsqrt(fpcr, x).tb(),
            (false, false, 0b11000) => fround(fpcr, x, 0).tb(),
            (false, false, 0b11001) => fround(fpcr, x, 2).tb(),
            (false, true, 0b11000) => fround(fpcr, x, 1).tb(),
            (false, true, 0b11001) => fround(fpcr, x, 3).tb(),
            (true, false, 0b11000) => fround(fpcr, x, 4).tb(),
            (true, false, 0b11001) | (true, true, 0b11001) => fround(fpcr, x, fpcr_mode(fpcr)).tb(),
            (_, false, 0b11010) => to_int(0),
            (_, false, 0b11011) => to_int(2),
            (_, false, 0b11100) => to_int(4),
            (_, true, 0b11010) => to_int(1),
            (_, true, 0b11011) => to_int(3),
            (_, false, 0b11101) => T::from_int(a, bitsz, !u).tb(),
            // Estimates: computed exactly (hardware gives ~8 bits; Newton steps converge the same way).
            (false, true, 0b11101) => fbin(fpcr, FOp::Div, T::c(1.0), x).tb(),
            (true, true, 0b11101) => fbin(fpcr, FOp::Div, T::c(1.0), fsqrt(fpcr, x)).tb(),
            _ => return None,
        })
    })
}

fn reduce(v: &[u64], f: &dyn Fn(u64, u64) -> u64) -> u64 {
    if v.len() == 1 {
        v[0]
    } else {
        let (a, b) = v.split_at(v.len() / 2);
        f(reduce(a, f), reduce(b, f))
    }
}

// ------------------------------------------------------------------ execution

impl Machine {
    fn und(&self, pc: u64) -> Fault {
        Fault::Undefined { pc, insn: self.mem.read_u32(pc).unwrap_or(0) }
    }

    fn ld_v(&self, pc: u64, addr: u64, size: u8) -> Result<u128, Fault> {
        if size == 4 {
            let lo = self.ld(pc, addr, 3)? as u128;
            let hi = self.ld(pc, addr.wrapping_add(8), 3)? as u128;
            Ok(hi << 64 | lo)
        } else {
            Ok(self.ld(pc, addr, size)? as u128)
        }
    }

    fn st_v(&mut self, pc: u64, addr: u64, size: u8, v: u128) -> Result<(), Fault> {
        if size == 4 {
            self.st(pc, addr, 3, v as u64)?;
            self.st(pc, addr.wrapping_add(8), 3, (v >> 64) as u64)
        } else {
            self.st(pc, addr, size, v as u64)
        }
    }

    fn fget(&self, r: u8) -> u64 {
        self.cpu.vr[r as usize] as u64
    }

    fn fset(&mut self, r: u8, ft: u8, bits: u64) {
        self.cpu.vr[r as usize] = if ft == 0 { bits as u32 as u128 } else { bits as u128 };
    }

    pub(crate) fn exec_simd(&mut self, op: SimdOp, pc: u64) -> Result<(), Fault> {
        use SimdOp::*;
        let fpcr = self.cpu.fpcr;
        match op {
            LdSt { size, load, rt, rn, off, idx } => {
                let base = self.xsp(rn);
                let upd = base.wrapping_add(off as u64);
                let addr = if idx == Index::Post { base } else { upd };
                if load {
                    self.cpu.vr[rt as usize] = self.ld_v(pc, addr, size)?;
                } else {
                    self.st_v(pc, addr, size, self.cpu.vr[rt as usize])?;
                }
                if idx != Index::Offset {
                    self.set_xsp(rn, upd);
                }
            }
            LdStReg { size, load, rt, rn, rm, ext, amt } => {
                let off = crate::machine::extend(self.x(rm), ext, amt);
                let addr = self.xsp(rn).wrapping_add(off);
                if load {
                    self.cpu.vr[rt as usize] = self.ld_v(pc, addr, size)?;
                } else {
                    self.st_v(pc, addr, size, self.cpu.vr[rt as usize])?;
                }
            }
            LdrLit { size, rt, off } => {
                self.cpu.vr[rt as usize] = self.ld_v(pc, pc.wrapping_add(off as u64), size)?;
            }
            Ldp { size, load, rt, rt2, rn, off, idx } => {
                let base = self.xsp(rn);
                let upd = base.wrapping_add(off as u64);
                let addr = if idx == Index::Post { base } else { upd };
                let addr2 = addr.wrapping_add(1 << size);
                if load {
                    let a = self.ld_v(pc, addr, size)?;
                    let b = self.ld_v(pc, addr2, size)?;
                    self.cpu.vr[rt as usize] = a;
                    self.cpu.vr[rt2 as usize] = b;
                } else {
                    let (a, b) = (self.cpu.vr[rt as usize], self.cpu.vr[rt2 as usize]);
                    self.st_v(pc, addr, size, a)?;
                    self.st_v(pc, addr2, size, b)?;
                }
                if idx != Index::Offset {
                    self.set_xsp(rn, upd);
                }
            }
            LdStMulti { q, load, size, rpt, selem, rt, rn, rm, post } => {
                let base = self.xsp(rn);
                let n = lanes(q, size);
                let eb = 1u64 << size;
                let mut addr = base;
                for r in 0..rpt {
                    for e in 0..n {
                        for s in 0..selem {
                            let t = ((rt + r + s) % 32) as usize;
                            if load {
                                let v = self.ld(pc, addr, size)?;
                                if e == 0 {
                                    self.cpu.vr[t] = 0;
                                }
                                set_elem(&mut self.cpu.vr[t], size, e, v);
                            } else {
                                let v = elem(self.cpu.vr[t], size, e);
                                self.st(pc, addr, size, v)?;
                            }
                            addr = addr.wrapping_add(eb);
                        }
                    }
                }
                if post {
                    let inc = if rm == 31 { addr - base } else { self.x(rm) };
                    self.set_xsp(rn, base.wrapping_add(inc));
                }
            }
            LdStSingle { q, load, size, selem, index, replicate, rt, rn, rm, post } => {
                let base = self.xsp(rn);
                let mut addr = base;
                for s in 0..selem {
                    let t = ((rt + s) % 32) as usize;
                    if replicate {
                        let v = self.ld(pc, addr, size)?;
                        let mut r = 0;
                        for e in 0..lanes(q, size) {
                            set_elem(&mut r, size, e, v);
                        }
                        self.cpu.vr[t] = r;
                    } else if load {
                        let v = self.ld(pc, addr, size)?;
                        set_elem(&mut self.cpu.vr[t], size, index as usize, v);
                    } else {
                        let v = elem(self.cpu.vr[t], size, index as usize);
                        self.st(pc, addr, size, v)?;
                    }
                    addr = addr.wrapping_add(1 << size);
                }
                if post {
                    let inc = if rm == 31 { addr - base } else { self.x(rm) };
                    self.set_xsp(rn, base.wrapping_add(inc));
                }
            }

            Fp1 { ft, op, rd, rn } => {
                let a = self.fget(rn);
                let (r, rft) = with_ft!(ft, T => {
                    let x = T::fb(a);
                    match op {
                        0 => (x.tb(), ft),
                        1 => (fabs(x).tb(), ft),
                        2 => ((x.tb() ^ T::SIGN), ft),
                        3 => (fsqrt(fpcr, x).tb(), ft),
                        4 => (fcvt(fpcr, a, false), 0),
                        5 => (fcvt(fpcr, a, true), 1),
                        8 => (fround(fpcr, x, 0).tb(), ft),
                        9 => (fround(fpcr, x, 1).tb(), ft),
                        10 => (fround(fpcr, x, 2).tb(), ft),
                        11 => (fround(fpcr, x, 3).tb(), ft),
                        12 => (fround(fpcr, x, 4).tb(), ft),
                        _ => (fround(fpcr, x, fpcr_mode(fpcr)).tb(), ft),
                    }
                });
                self.fset(rd, rft, r);
            }
            Fp2 { ft, op, rd, rn, rm } => {
                let (a, b) = (self.fget(rn), self.fget(rm));
                let r = with_ft!(ft, T => fbin(fpcr, FOp::from_fp2(op), T::fb(a), T::fb(b)).tb());
                self.fset(rd, ft, r);
            }
            Fp3 { ft, op, rd, rn, rm, ra } => {
                let (a, b, c) = (self.fget(rn), self.fget(rm), self.fget(ra));
                let r = with_ft!(ft, T => {
                    let (x, y, acc) = (T::fb(a), T::fb(b), T::fb(c));
                    match op {
                        0 => ffma(fpcr, acc, x, y),
                        1 => ffma(fpcr, acc, -x, y),
                        2 => ffma(fpcr, -acc, -x, y),
                        _ => ffma(fpcr, -acc, x, y),
                    }
                    .tb()
                });
                self.fset(rd, ft, r);
            }
            FpCmp { ft, zero, rn, rm } => {
                let a = self.fget(rn);
                let b = if zero { 0 } else { self.fget(rm) };
                let f = with_ft!(ft, T => fcmp_flags(T::fb(a), T::fb(b)));
                self.set_flags(f);
            }
            FpCcmp { ft, rn, rm, nzcv, cond } => {
                if self.cond(cond) {
                    let (a, b) = (self.fget(rn), self.fget(rm));
                    let f = with_ft!(ft, T => fcmp_flags(T::fb(a), T::fb(b)));
                    self.set_flags(f);
                } else {
                    self.set_nzcv(nzcv);
                }
            }
            FpCsel { ft, rd, rn, rm, cond } => {
                let v = if self.cond(cond) { self.fget(rn) } else { self.fget(rm) };
                self.fset(rd, ft, v);
            }
            FpImm { rd, bits } => self.cpu.vr[rd as usize] = bits as u128,
            FpToInt { ft, sf, signed, rmode, fbits, rd, rn } => {
                let a = self.fget(rn);
                let w = if sf { 64 } else { 32 };
                let scale = 2f64.powi(fbits as i32);
                let r = with_ft!(ft, T => (T::fb(a) * T::c(scale)).rnd(rmode).to_int(w, signed));
                self.set_x(rd, r);
            }
            IntToFp { ft, sf, signed, fbits, rd, rn } => {
                let a = self.x(rn);
                let scale = 2f64.powi(fbits as i32);
                let r = with_ft!(ft, T => (T::from_int(a, if sf { 64 } else { 32 }, signed) / T::c(scale)).tb());
                self.fset(rd, ft, r);
            }
            FmovToGen { kind, rd, rn } => {
                let v = self.cpu.vr[rn as usize];
                self.set_x(rd, match kind {
                    0 => v as u32 as u64,
                    1 => v as u64,
                    _ => (v >> 64) as u64,
                });
            }
            FmovFromGen { kind, rd, rn } => {
                let x = self.x(rn) as u128;
                let r = &mut self.cpu.vr[rd as usize];
                *r = match kind {
                    0 => x as u32 as u128,
                    1 => x,
                    _ => low64(*r) | x << 64,
                };
            }

            V3 { q, u, size, opc, scalar, rd, rn, rm } => {
                let (n, m, d) = (self.cpu.vr[rn as usize], self.cpu.vr[rm as usize], self.cpu.vr[rd as usize]);
                if opc == 0b00011 {
                    let r = match (u, size) {
                        (false, 0) => n & m,
                        (false, 1) => n & !m,
                        (false, 2) => n | m,
                        (false, _) => n | !m,
                        (true, 0) => n ^ m,
                        (true, 1) => (d & n) | (!d & m),
                        (true, 2) => (d & !m) | (n & m),
                        (true, _) => (d & m) | (n & !m),
                    };
                    self.cpu.vr[rd as usize] = if q { r } else { low64(r) };
                    return Ok(());
                }
                let fp = opc >= 0b11000;
                let esz = if fp { 2 + (size & 1) } else { size };
                let total = if scalar { 1 } else { lanes(q, esz) };
                let pairwise = !scalar
                    && if fp { is_fp_pairwise(u, size, opc) } else { matches!(opc, 0b10100 | 0b10101) || (!u && opc == 0b10111) };
                let mut r = 0u128;
                for i in 0..total {
                    let (a, b) = if pairwise {
                        let cat = |k: usize| if k < total { elem(n, esz, k) } else { elem(m, esz, k - total) };
                        (cat(2 * i), cat(2 * i + 1))
                    } else {
                        (elem(n, esz, i), elem(m, esz, i))
                    };
                    let dv = elem(d, esz, i);
                    let v = if fp { v3_fp(u, size >> 1 == 1, opc, esz, a, b, dv, fpcr) } else { v3_int(u, opc, esz, a, b, dv) };
                    set_elem(&mut r, esz, i, v.ok_or_else(|| self.und(pc))?);
                }
                self.cpu.vr[rd as usize] = r;
            }
            V2 { q, u, size, opc, scalar, rd, rn } => self.exec_v2(pc, q, u, size, opc, scalar, rd, rn)?,
            VAcross { q, u, size, opc, rd, rn } => {
                let n = self.cpu.vr[rn as usize];
                let fp = opc == 0b01100 || opc == 0b01111;
                let esz = if fp { 2 + (size & 1) } else { size };
                let v: Vec<u64> = (0..lanes(q, esz)).map(|i| elem(n, esz, i)).collect();
                let (r, rsz) = match (u, opc) {
                    (_, 0b00011) => {
                        let s: i128 = v.iter().map(|&x| if u { x as i128 } else { sx(x, esz) as i128 }).sum();
                        (s as u64, esz + 1)
                    }
                    (false, 0b11011) => (v.iter().fold(0u64, |a, &x| a.wrapping_add(x)), esz),
                    (_, 0b01010) | (_, 0b11010) => {
                        let key = |x: u64| if u { x as i128 } else { sx(x, esz) as i128 };
                        let it = v.iter().copied();
                        let r = if opc == 0b01010 { it.max_by_key(|&x| key(x)) } else { it.min_by_key(|&x| key(x)) };
                        (r.unwrap_or(0), esz)
                    }
                    (true, 0b01100) | (true, 0b01111) => {
                        let fop = match (opc, size >> 1) {
                            (0b01100, 0) => FOp::MaxNm,
                            (0b01100, _) => FOp::MinNm,
                            (_, 0) => FOp::Max,
                            _ => FOp::Min,
                        };
                        let f = |a: u64, b: u64| with_ft!(esz - 2, T => fbin(fpcr, fop, T::fb(a), T::fb(b)).tb());
                        (reduce(&v, &f), esz)
                    }
                    _ => return Err(self.und(pc)),
                };
                self.cpu.vr[rd as usize] = (r & emask(rsz)) as u128;
            }
            VPairScalar { u, size, opc, rd, rn } => {
                let n = self.cpu.vr[rn as usize];
                let r = match (u, opc) {
                    (false, 0b11011) if size == 3 => elem(n, 3, 0).wrapping_add(elem(n, 3, 1)),
                    (true, 0b01100) | (true, 0b01101) | (true, 0b01111) => {
                        let esz = 2 + (size & 1);
                        let fop = match (opc, size >> 1) {
                            (0b01101, 0) => FOp::Add,
                            (0b01100, 0) => FOp::MaxNm,
                            (0b01100, _) => FOp::MinNm,
                            (0b01111, 0) => FOp::Max,
                            (0b01111, _) => FOp::Min,
                            _ => return Err(self.und(pc)),
                        };
                        let (a, b) = (elem(n, esz, 0), elem(n, esz, 1));
                        with_ft!(esz - 2, T => fbin(fpcr, fop, T::fb(a), T::fb(b)).tb())
                    }
                    _ => return Err(self.und(pc)),
                };
                self.cpu.vr[rd as usize] = r as u128;
            }
            VCopy { q, op, imm5, imm4, scalar, rd, rn } => {
                let esz = imm5.trailing_zeros() as u8;
                let idx = (imm5 >> (esz + 1)) as usize;
                let n = self.cpu.vr[rn as usize];
                if scalar {
                    self.cpu.vr[rd as usize] = elem(n, esz, idx) as u128;
                    return Ok(());
                }
                match (op, imm4) {
                    (true, _) => {
                        let src = (imm4 >> esz) as usize;
                        let v = elem(n, esz, src);
                        set_elem(&mut self.cpu.vr[rd as usize], esz, idx, v);
                    }
                    (false, 0) | (false, 1) => {
                        let v = if imm4 == 0 { elem(n, esz, idx) } else { self.x(rn) & emask(esz) };
                        let mut r = 0;
                        for e in 0..lanes(q, esz) {
                            set_elem(&mut r, esz, e, v);
                        }
                        self.cpu.vr[rd as usize] = r;
                    }
                    (false, 3) => {
                        let v = self.x(rn);
                        set_elem(&mut self.cpu.vr[rd as usize], esz, idx, v);
                    }
                    (false, 5) => {
                        let v = sx(elem(n, esz, idx), esz) as u64;
                        self.set_x(rd, if q { v } else { v as u32 as u64 });
                    }
                    (false, 7) => self.set_x(rd, elem(n, esz, idx)),
                    _ => return Err(self.und(pc)),
                }
            }
            VModImm { q, kind, imm, rd } => {
                let imm = imm as u128 | (imm as u128) << 64;
                let d = self.cpu.vr[rd as usize];
                let r = match kind {
                    ModKind::Movi => imm,
                    ModKind::Mvni => !imm,
                    ModKind::Orr => d | imm,
                    ModKind::Bic => d & !imm,
                };
                self.cpu.vr[rd as usize] = if q { r } else { low64(r) };
            }
            VShift { q, u, esz, immhb, opc, scalar, rd, rn } => self.exec_shift(pc, q, u, esz, immhb, opc, scalar, rd, rn)?,
            VPerm { q, size, opc, rd, rn, rm } => {
                let (n, m) = (self.cpu.vr[rn as usize], self.cpu.vr[rm as usize]);
                let total = lanes(q, size);
                let half = total / 2;
                let mut r = 0u128;
                for i in 0..total {
                    let (p, odd) = (i / 2, i % 2 == 1);
                    let v = match opc {
                        1 | 5 => {
                            let k = 2 * i + (opc == 5) as usize;
                            if k < total { elem(n, size, k) } else { elem(m, size, k - total) }
                        }
                        2 | 6 => {
                            let k = 2 * p + (opc == 6) as usize;
                            if odd { elem(m, size, k) } else { elem(n, size, k) }
                        }
                        3 | 7 => {
                            let k = p + if opc == 7 { half } else { 0 };
                            if odd { elem(m, size, k) } else { elem(n, size, k) }
                        }
                        _ => return Err(self.und(pc)),
                    };
                    set_elem(&mut r, size, i, v);
                }
                self.cpu.vr[rd as usize] = r;
            }
            VExt { q, imm4, rd, rn, rm } => {
                let (n, m) = (self.cpu.vr[rn as usize], self.cpu.vr[rm as usize]);
                let total = lanes(q, 0);
                if !q && imm4 >= 8 {
                    return Err(self.und(pc));
                }
                let mut r = 0u128;
                for i in 0..total {
                    let k = i + imm4 as usize;
                    let v = if k < total { elem(n, 0, k) } else { elem(m, 0, k - total) };
                    set_elem(&mut r, 0, i, v);
                }
                self.cpu.vr[rd as usize] = r;
            }
            VTbl { q, len, tbx, rd, rn, rm } => {
                let idxv = self.cpu.vr[rm as usize];
                let d = self.cpu.vr[rd as usize];
                let regs = len as usize + 1;
                let mut r = 0u128;
                for i in 0..lanes(q, 0) {
                    let k = elem(idxv, 0, i) as usize;
                    let v = if k < 16 * regs {
                        elem(self.cpu.vr[(rn as usize + k / 16) % 32], 0, k % 16)
                    } else if tbx {
                        elem(d, 0, i)
                    } else {
                        0
                    };
                    set_elem(&mut r, 0, i, v);
                }
                self.cpu.vr[rd as usize] = r;
            }
            V3Diff { q, u, size, opc, rd, rn, rm } => {
                let (n, m, d) = (self.cpu.vr[rn as usize], self.cpu.vr[rm as usize], self.cpu.vr[rd as usize]);
                if opc == 0b1110 && !u && (size == 0 || size == 3) {
                    // PMULL{2}: carry-less multiply, 8x8 -> 16 bits per lane,
                    // or one 64x64 -> 128 (the crypto extension's form).
                    let half = if q { 1 } else { 0 };
                    self.cpu.vr[rd as usize] = if size == 3 {
                        clmul(elem(n, 3, half), elem(m, 3, half))
                    } else {
                        let mut r = 0u128;
                        for i in 0..8 {
                            set_elem(&mut r, 1, i, clmul(elem(n, 0, i + 8 * half), elem(m, 0, i + 8 * half)) as u64);
                        }
                        r
                    };
                    return Ok(());
                }
                if size == 3 {
                    return Err(self.und(pc));
                }
                let w = size + 1;
                let cnt = 8usize >> size;
                let off = if q { cnt } else { 0 };
                let ext = |v: u128, e: u8, i: usize| -> i128 {
                    let x = elem(v, e, i);
                    if u { x as i128 } else { sx(x, e) as i128 }
                };
                let mut r = 0u128;
                if opc == 0b0100 || opc == 0b0110 {
                    // ADDHN/SUBHN (+ rounding when U): narrow high halves into a half.
                    let bitsz = 8u32 << size;
                    for i in 0..cnt {
                        let (a, b) = (elem(n, w, i) as u128, elem(m, w, i) as u128);
                        let mut s = if opc == 0b0100 { a.wrapping_add(b) } else { a.wrapping_sub(b) };
                        if u {
                            s = s.wrapping_add(1 << (bitsz - 1));
                        }
                        set_elem(&mut r, size, i + off, (s >> bitsz) as u64);
                    }
                    self.cpu.vr[rd as usize] = if q { r | low64(d) } else { r };
                    return Ok(());
                }
                for i in 0..cnt {
                    let (a, b) = (ext(n, size, i + off), ext(m, size, i + off));
                    let acc = elem(d, w, i);
                    let v = match opc {
                        0b0000 => (a + b) as u64,
                        0b0001 => (ext(n, w, i) + b) as u64,
                        0b0010 => (a - b) as u64,
                        0b0011 => (ext(n, w, i) - b) as u64,
                        0b0101 => acc.wrapping_add((a - b).unsigned_abs() as u64),
                        0b0111 => (a - b).unsigned_abs() as u64,
                        0b1000 => acc.wrapping_add((a * b) as u64),
                        0b1010 => acc.wrapping_sub((a * b) as u64),
                        0b1100 => (a * b) as u64,
                        _ => return Err(self.und(pc)),
                    };
                    set_elem(&mut r, w, i, v);
                }
                self.cpu.vr[rd as usize] = r;
            }
            VElem { q, u, size, opc, scalar, index, rd, rn, rm } => {
                let (n, d) = (self.cpu.vr[rn as usize], self.cpu.vr[rd as usize]);
                let e = elem(self.cpu.vr[rm as usize], size, index as usize);
                let long = opc == 0b1010 || opc == 0b0010 || opc == 0b0110;
                let mut r = 0u128;
                if long {
                    let cnt = 8usize >> size;
                    let off = if q { cnt } else { 0 };
                    let ext = |x: u64| if u { x as i128 } else { sx(x, size) as i128 };
                    for i in 0..cnt {
                        let p = (ext(elem(n, size, i + off)) * ext(e)) as u64;
                        let acc = elem(d, size + 1, i);
                        let v = match opc {
                            0b1010 => p,
                            0b0010 => acc.wrapping_add(p),
                            _ => acc.wrapping_sub(p),
                        };
                        set_elem(&mut r, size + 1, i, v);
                    }
                    self.cpu.vr[rd as usize] = r;
                    return Ok(());
                }
                let total = if scalar { 1 } else { lanes(q, size) };
                for i in 0..total {
                    let a = elem(n, size, i);
                    let acc = elem(d, size, i);
                    let v = match (u, opc) {
                        (false, 0b1000) => a.wrapping_mul(e),
                        (true, 0b0000) => acc.wrapping_add(a.wrapping_mul(e)),
                        (true, 0b0100) => acc.wrapping_sub(a.wrapping_mul(e)),
                        (_, 0b0001) | (_, 0b0101) | (_, 0b1001) if size >= 2 => with_ft!(size - 2, T => {
                            let (x, y, c) = (T::fb(a), T::fb(e), T::fb(acc));
                            match (u, opc) {
                                (false, 0b0001) => ffma(fpcr, c, x, y),
                                (false, 0b0101) => ffma(fpcr, c, -x, y),
                                (false, 0b1001) => fbin(fpcr, FOp::Mul, x, y),
                                (true, 0b1001) => fbin(fpcr, FOp::MulX, x, y),
                                _ => return Err(self.und(pc)),
                            }
                            .tb()
                        }),
                        _ => return Err(self.und(pc)),
                    };
                    set_elem(&mut r, size, i, v);
                }
                self.cpu.vr[rd as usize] = r;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_v2(&mut self, pc: u64, q: bool, u: bool, size: u8, opc: u8, scalar: bool, rd: u8, rn: u8) -> Result<(), Fault> {
        let fpcr = self.cpu.fpcr;
        let n = self.cpu.vr[rn as usize];
        let d = self.cpu.vr[rd as usize];
        // Narrowing: XTN, SQXTN, UQXTN, SQXTUN, FCVTN.
        if matches!((u, opc), (_, 0b10010) | (_, 0b10100) | (false, 0b10110)) {
            let (dsz, ssz) = if opc == 0b10110 { (2, 3) } else { (size, size + 1) };
            if ssz > 3 || (opc == 0b10110 && size & 1 == 0) {
                return Err(self.und(pc));
            }
            let cnt = if scalar { 1 } else { 8usize >> dsz };
            let off = if q && !scalar { cnt } else { 0 };
            let mut r = 0u128;
            for i in 0..cnt {
                let x = elem(n, ssz, i);
                let v = match (u, opc) {
                    (false, 0b10010) => x,
                    (false, 0b10100) => sat_s(sx(x, ssz) as i128, dsz),
                    (true, 0b10100) => sat_u(x as i128, dsz),
                    (true, 0b10010) => sat_u(sx(x, ssz) as i128, dsz),
                    _ => fcvt(fpcr, x, false),
                };
                set_elem(&mut r, dsz, i + off, v);
            }
            self.cpu.vr[rd as usize] = if off > 0 { r | low64(d) } else { r };
            return Ok(());
        }
        // FCVTL: single -> double from the low or high half.
        if !u && opc == 0b10111 {
            if size & 1 == 0 {
                return Err(self.und(pc));
            }
            let off = if q { 2 } else { 0 };
            let mut r = 0u128;
            for i in 0..2 {
                set_elem(&mut r, 3, i, fcvt(fpcr, elem(n, 2, i + off), true));
            }
            self.cpu.vr[rd as usize] = r;
            return Ok(());
        }
        // SHLL/SHLL2: widen the low (high) half's elements, shifted left by
        // their size.
        if u && opc == 0b10011 && !scalar {
            if size == 3 {
                return Err(self.und(pc));
            }
            let off = if q { 8usize >> size } else { 0 };
            let mut r = 0u128;
            for i in 0..(8usize >> size) {
                set_elem(&mut r, size + 1, i, elem(n, size, i + off) << (8 << size));
            }
            self.cpu.vr[rd as usize] = r;
            return Ok(());
        }
        // SADDLP/UADDLP, and SADALP/UADALP (which add to the destination).
        if opc == 0b00010 || opc == 0b00110 {
            if size == 3 {
                return Err(self.und(pc));
            }
            let w = size + 1;
            let mut r = 0u128;
            for i in 0..lanes(q, w) {
                let f = |x: u64| if u { x as i128 } else { sx(x, size) as i128 };
                let acc = if opc == 0b00110 { elem(d, w, i) as i128 } else { 0 };
                set_elem(&mut r, w, i, (acc + f(elem(n, size, 2 * i)) + f(elem(n, size, 2 * i + 1))) as u64);
            }
            self.cpu.vr[rd as usize] = r;
            return Ok(());
        }
        // REV16/REV32/REV64.
        if opc <= 1 {
            let container = match (u, opc) {
                (false, 0) => 3,
                (true, 0) => 2,
                _ => 1,
            };
            if size >= container {
                return Err(self.und(pc));
            }
            let k = 1usize << (container - size);
            let mut r = 0u128;
            for i in 0..lanes(q, size) {
                set_elem(&mut r, size, i, elem(n, size, (i / k) * k + (k - 1 - i % k)));
            }
            self.cpu.vr[rd as usize] = r;
            return Ok(());
        }
        // NOT / RBIT (whole bytes).
        if u && opc == 0b00101 {
            let mut r = match size {
                0 => !n,
                1 => (0..16).fold(0u128, |acc, i| acc | ((elem(n, 0, i) as u8).reverse_bits() as u128) << (8 * i)),
                _ => return Err(self.und(pc)),
            };
            if !q {
                r = low64(r);
            }
            self.cpu.vr[rd as usize] = r;
            return Ok(());
        }
        let fp = opc >= 0b01100 && opc != 0b10010 && opc != 0b10100;
        let esz = if fp { 2 + (size & 1) } else { size };
        let total = if scalar { 1 } else { lanes(q, esz) };
        let mut r = 0u128;
        for i in 0..total {
            let a = elem(n, esz, i);
            let v = if fp { v2_fp(u, size >> 1 == 1, opc, esz, a, fpcr) } else { v2_int(u, opc, esz, a) };
            set_elem(&mut r, esz, i, v.ok_or_else(|| self.und(pc))?);
        }
        self.cpu.vr[rd as usize] = r;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_shift(&mut self, pc: u64, q: bool, u: bool, esz: u8, immhb: u8, opc: u8, scalar: bool, rd: u8, rn: u8) -> Result<(), Fault> {
        let n = self.cpu.vr[rn as usize];
        let d = self.cpu.vr[rd as usize];
        let bitsz = 8u32 << esz;
        let rsh = 2 * bitsz - immhb as u32; // right shift amount (1..=bitsz)
        let lsh = immhb as u32 - bitsz; // left shift amount (0..bitsz)
        let shr = |x: u64, round: bool| -> u64 {
            let v: i128 = if u { x as i128 } else { sx(x, esz) as i128 };
            let v = if round { v + (1i128 << (rsh - 1)) } else { v };
            (v >> rsh) as u64
        };
        // Narrowing right shifts: SHRN, RSHRN, SQSHRN, UQSHRN, SQSHRUN (immh gives the narrow size).
        if matches!((u, opc), (false, 0b10000) | (false, 0b10001) | (_, 0b10010) | (true, 0b10000)) {
            if esz == 3 {
                return Err(self.und(pc));
            }
            let wsz = esz + 1;
            let cnt = if scalar { 1 } else { 8usize >> esz };
            let off = if q && !scalar { cnt } else { 0 };
            let mut r = 0u128;
            for i in 0..cnt {
                let x = elem(n, wsz, i);
                let signed_src = !(u && opc == 0b10010);
                let wide: i128 = if signed_src && opc != 0b10000 && opc != 0b10001 { sx(x, wsz) as i128 } else { x as i128 };
                let v = match (u, opc) {
                    (false, 0b10000) => x >> rsh,
                    (false, 0b10001) => ((x as u128 + (1u128 << (rsh - 1))) >> rsh) as u64,
                    (false, 0b10010) => sat_s(wide >> rsh, esz),
                    (true, 0b10010) => sat_u(wide >> rsh, esz),
                    _ => sat_u(wide >> rsh, esz), // SQSHRUN
                };
                set_elem(&mut r, esz, i + off, v);
            }
            self.cpu.vr[rd as usize] = if off > 0 { r | low64(d) } else { r };
            return Ok(());
        }
        // SSHLL/USHLL (UXTL/SXTL).
        if opc == 0b10100 {
            if esz == 3 {
                return Err(self.und(pc));
            }
            let cnt = 8usize >> esz;
            let off = if q { cnt } else { 0 };
            let mut r = 0u128;
            for i in 0..cnt {
                let x = elem(n, esz, i + off);
                let v = if u { x } else { sx(x, esz) as u64 };
                set_elem(&mut r, esz + 1, i, v << lsh);
            }
            self.cpu.vr[rd as usize] = r;
            return Ok(());
        }
        let total = if scalar { 1 } else { lanes(q, esz) };
        let mut r = 0u128;
        for i in 0..total {
            let a = elem(n, esz, i);
            let acc = elem(d, esz, i);
            let v = match (u, opc) {
                (_, 0b00000) => shr(a, false),
                (_, 0b00010) => acc.wrapping_add(shr(a, false)),
                (_, 0b00100) => shr(a, true),
                (_, 0b00110) => acc.wrapping_add(shr(a, true)),
                (false, 0b01010) => a << lsh,
                (true, 0b01010) => (a << lsh) | (acc & ((1u64 << lsh) - 1)),
                (true, 0b01000) => {
                    let mask = if rsh >= 64 { 0 } else { emask(esz) >> rsh };
                    (acc & !mask) | if rsh >= 64 { 0 } else { a >> rsh }
                }
                (_, 0b11100) | (_, 0b11111) if esz >= 2 => {
                    let fbits = rsh as i32;
                    with_ft!(esz - 2, T => {
                        if opc == 0b11100 {
                            (T::from_int(a, bitsz, !u) / T::c(2f64.powi(fbits))).tb()
                        } else {
                            (T::fb(a) * T::c(2f64.powi(fbits))).rnd(3).to_int(bitsz, !u)
                        }
                    })
                }
                _ => return Err(self.und(pc)),
            };
            set_elem(&mut r, esz, i, v);
        }
        self.cpu.vr[rd as usize] = r;
        Ok(())
    }
}
