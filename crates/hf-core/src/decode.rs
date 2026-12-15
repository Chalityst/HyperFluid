//! AArch64 instruction decoder.
//!
//! Instructions are decoded once into a compact [`Op`] and cached by the
//! machine, so the hot loop never re-parses instruction bits.

use crate::bits::{bit, bits, decode_bit_masks, sext};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MovKind {
    N,
    Z,
    K,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shift {
    Lsl,
    Lsr,
    Asr,
    Ror,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extend {
    Uxtb,
    Uxth,
    Uxtw,
    Uxtx,
    Sxtb,
    Sxth,
    Sxtw,
    Sxtx,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Index {
    Offset,
    Pre,
    Post,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LdKind {
    Store,
    /// Load, zero-extend.
    Zext,
    /// Load, sign-extend to 64 bits.
    Sext64,
    /// Load, sign-extend to 32 bits.
    Sext32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogicOp {
    And,
    Orr,
    Eor,
    Ands,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BfmKind {
    Signed,
    Insert,
    Unsigned,
}

/// A decoded instruction. Register numbers are 0..=31; whether 31 means
/// XZR or SP depends on the instruction and is handled by the executor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// Cache sentinel: slot not yet decoded.
    Undecoded,
    Nop,
    Undefined { insn: u32 },

    MovWide { sf: bool, kind: MovKind, rd: u8, imm16: u16, hw: u8 },
    Adr { rd: u8, page: bool, imm: i64 },
    AddSubImm { sf: bool, sub: bool, s: bool, rd: u8, rn: u8, imm: u32 },
    AddSubShift { sf: bool, sub: bool, s: bool, rd: u8, rn: u8, rm: u8, shift: Shift, amt: u8 },
    AddSubExt { sf: bool, sub: bool, s: bool, rd: u8, rn: u8, rm: u8, ext: Extend, amt: u8 },
    /// ADC/ADCS/SBC/SBCS.
    AddSubCarry { sf: bool, sub: bool, s: bool, rd: u8, rn: u8, rm: u8 },
    LogicImm { sf: bool, op: LogicOp, rd: u8, rn: u8, imm: u64 },
    LogicShift { sf: bool, op: LogicOp, inv: bool, rd: u8, rn: u8, rm: u8, shift: Shift, amt: u8 },
    Bfm { sf: bool, kind: BfmKind, rd: u8, rn: u8, immr: u8, imms: u8, wmask: u64, tmask: u64 },
    Extr { sf: bool, rd: u8, rn: u8, rm: u8, lsb: u8 },

    B { link: bool, off: i64 },
    BCond { cond: u8, off: i64 },
    Cbz { sf: bool, nz: bool, rt: u8, off: i64 },
    Tbz { nz: bool, rt: u8, bit: u8, off: i64 },
    BrReg { rn: u8, link: bool },

    Ldst { size: u8, kind: LdKind, rt: u8, rn: u8, off: i64, idx: Index },
    LdstReg { size: u8, kind: LdKind, rt: u8, rn: u8, rm: u8, ext: Extend, amt: u8 },
    LdrLit { size: u8, sext: bool, rt: u8, off: i64 },
    Ldp { size: u8, load: bool, sext: bool, rt: u8, rt2: u8, rn: u8, off: i64, idx: Index },

    MulAdd { sf: bool, sub: bool, rd: u8, rn: u8, rm: u8, ra: u8 },
    MulAddL { signed: bool, sub: bool, rd: u8, rn: u8, rm: u8, ra: u8 },
    MulHigh { signed: bool, rd: u8, rn: u8, rm: u8 },
    Div { sf: bool, signed: bool, rd: u8, rn: u8, rm: u8 },
    ShiftV { sf: bool, shift: Shift, rd: u8, rn: u8, rm: u8 },
    /// CRC32{B,H,W,X} / CRC32C{B,H,W,X}: `size` is log2 of the data bytes.
    Crc32 { castagnoli: bool, size: u8, rd: u8, rn: u8, rm: u8 },
    CondSel { sf: bool, inv: bool, inc: bool, cond: u8, rd: u8, rn: u8, rm: u8 },
    CondCmp { sf: bool, sub: bool, imm: bool, rn: u8, rm: u8, nzcv: u8, cond: u8 },
    Clz { sf: bool, rd: u8, rn: u8 },
    Rbit { sf: bool, rd: u8, rn: u8 },
    /// `bytes`: 1 = REV16, 2 = REV32 (or 32-bit REV), 3 = REV64.
    Rev { sf: bool, bytes: u8, rd: u8, rn: u8 },

    /// Load/store exclusive (LDXR/STXR/LDAXR/STLXR and pair forms).
    /// For stores, `rs` receives the status (0 = success).
    Excl { size: u8, load: bool, pair: bool, rs: u8, rt: u8, rt2: u8, rn: u8 },
    /// Compare and swap (CAS/CASA/CASL/CASAL, all sizes).
    Cas { size: u8, rs: u8, rt: u8, rn: u8 },
    /// LSE atomic read-modify-write; `op`: see [`AtomicOp`].
    Atomic { size: u8, op: AtomicOp, rs: u8, rt: u8, rn: u8 },

    /// MRS/MSR: `reg` is the 15-bit system register encoding (see [`sysreg`]).
    Mrs { rt: u8, reg: u16 },
    Msr { rt: u8, reg: u16 },

    /// Floating point and Advanced SIMD (see [`crate::simd`]).
    Simd(crate::simd::SimdOp),

    Svc { imm: u16 },
    Brk { imm: u16 },
    Hlt { imm: u16 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicOp {
    Add,
    Clr,
    Eor,
    Set,
    Smax,
    Smin,
    Umax,
    Umin,
    Swp,
}

/// System register encodings as `o0:op1:CRn:CRm:op2` (op0 is 2 or 3).
pub mod sysreg {
    pub const fn sr(op0: u16, op1: u16, crn: u16, crm: u16, op2: u16) -> u16 {
        ((op0 & 1) << 14) | (op1 << 11) | (crn << 7) | (crm << 3) | op2
    }
    pub const MIDR_EL1: u16 = sr(3, 0, 0, 0, 0);
    pub const CTR_EL0: u16 = sr(3, 3, 0, 0, 1);
    pub const DCZID_EL0: u16 = sr(3, 3, 0, 0, 7);
    pub const NZCV: u16 = sr(3, 3, 4, 2, 0);
    pub const FPCR: u16 = sr(3, 3, 4, 4, 0);
    pub const FPSR: u16 = sr(3, 3, 4, 4, 1);
    pub const TPIDR_EL0: u16 = sr(3, 3, 13, 0, 2);
    pub const TPIDRRO_EL0: u16 = sr(3, 3, 13, 0, 3);
    pub const CNTFRQ_EL0: u16 = sr(3, 3, 14, 0, 0);
    pub const CNTVCT_EL0: u16 = sr(3, 3, 14, 0, 2);
}

fn shift_of(v: u32) -> Shift {
    match v & 3 {
        0 => Shift::Lsl,
        1 => Shift::Lsr,
        2 => Shift::Asr,
        _ => Shift::Ror,
    }
}

pub(crate) fn extend_of(v: u32) -> Extend {
    match v & 7 {
        0 => Extend::Uxtb,
        1 => Extend::Uxth,
        2 => Extend::Uxtw,
        3 => Extend::Uxtx,
        4 => Extend::Sxtb,
        5 => Extend::Sxth,
        6 => Extend::Sxtw,
        _ => Extend::Sxtx,
    }
}

fn logic_of(v: u32) -> LogicOp {
    match v & 3 {
        0 => LogicOp::And,
        1 => LogicOp::Orr,
        2 => LogicOp::Eor,
        _ => LogicOp::Ands,
    }
}

/// Load/store kind from `size` and `opc`; `None` means unallocated.
fn ld_kind(size: u32, opc: u32) -> Option<LdKind> {
    match opc {
        0 => Some(LdKind::Store),
        1 => Some(LdKind::Zext),
        2 if size < 3 => Some(LdKind::Sext64),
        3 if size < 2 => Some(LdKind::Sext32),
        _ => None,
    }
}

pub fn decode(i: u32) -> Op {
    let rd = (i & 31) as u8;
    let rn = bits(i, 9, 5) as u8;
    let rm = bits(i, 20, 16) as u8;
    let sf = bit(i, 31);
    let und = Op::Undefined { insn: i };

    // ---------------- Data processing: immediate ----------------
    if i & 0x1F00_0000 == 0x1000_0000 {
        let imm = sext(((bits(i, 23, 5) as u64) << 2) | bits(i, 30, 29) as u64, 21);
        return Op::Adr { rd, page: sf, imm: if sf { imm << 12 } else { imm } };
    }
    if i & 0x1F80_0000 == 0x1100_0000 {
        let imm = bits(i, 21, 10) << (12 * bit(i, 22) as u32);
        return Op::AddSubImm { sf, sub: bit(i, 30), s: bit(i, 29), rd, rn, imm };
    }
    if i & 0x1F80_0000 == 0x1200_0000 {
        let n = bit(i, 22) as u32;
        if !sf && n == 1 {
            return und;
        }
        return match decode_bit_masks(n, bits(i, 15, 10), bits(i, 21, 16), true, sf) {
            Some((imm, _)) => Op::LogicImm { sf, op: logic_of(bits(i, 30, 29)), rd, rn, imm },
            None => und,
        };
    }
    if i & 0x1F80_0000 == 0x1280_0000 {
        let hw = bits(i, 22, 21);
        let kind = match bits(i, 30, 29) {
            0 => MovKind::N,
            2 => MovKind::Z,
            3 => MovKind::K,
            _ => return und,
        };
        if !sf && hw > 1 {
            return und;
        }
        return Op::MovWide { sf, kind, rd, imm16: bits(i, 20, 5) as u16, hw: hw as u8 };
    }
    if i & 0x1F80_0000 == 0x1300_0000 {
        let kind = match bits(i, 30, 29) {
            0 => BfmKind::Signed,
            1 => BfmKind::Insert,
            2 => BfmKind::Unsigned,
            _ => return und,
        };
        let n = bit(i, 22);
        let (immr, imms) = (bits(i, 21, 16), bits(i, 15, 10));
        if n != sf || (!sf && (immr > 31 || imms > 31)) {
            return und;
        }
        return match decode_bit_masks(n as u32, imms, immr, false, sf) {
            Some((wmask, tmask)) => {
                Op::Bfm { sf, kind, rd, rn, immr: immr as u8, imms: imms as u8, wmask, tmask }
            }
            None => und,
        };
    }
    if i & 0x1F80_0000 == 0x1380_0000 {
        let lsb = bits(i, 15, 10);
        if bit(i, 22) != sf || bit(i, 21) || bits(i, 30, 29) != 0 || (!sf && lsb > 31) {
            return und;
        }
        return Op::Extr { sf, rd, rn, rm, lsb: lsb as u8 };
    }

    // ---------------- Branches, exceptions, system ----------------
    if i & 0x7C00_0000 == 0x1400_0000 {
        return Op::B { link: sf, off: sext(bits(i, 25, 0) as u64, 26) << 2 };
    }
    if i & 0xFF00_0010 == 0x5400_0000 {
        return Op::BCond { cond: (i & 15) as u8, off: sext(bits(i, 23, 5) as u64, 19) << 2 };
    }
    if i & 0x7E00_0000 == 0x3400_0000 {
        return Op::Cbz { sf, nz: bit(i, 24), rt: rd, off: sext(bits(i, 23, 5) as u64, 19) << 2 };
    }
    if i & 0x7E00_0000 == 0x3600_0000 {
        let b = ((sf as u32) << 5) | bits(i, 23, 19);
        return Op::Tbz { nz: bit(i, 24), rt: rd, bit: b as u8, off: sext(bits(i, 18, 5) as u64, 14) << 2 };
    }
    match i & 0xFFFF_FC1F {
        0xD61F_0000 | 0xD65F_0000 => return Op::BrReg { rn, link: false },
        0xD63F_0000 => return Op::BrReg { rn, link: true },
        _ => {}
    }
    let imm16 = bits(i, 20, 5) as u16;
    match i & 0xFFE0_001F {
        0xD400_0001 => return Op::Svc { imm: imm16 },
        0xD420_0000 => return Op::Brk { imm: imm16 },
        0xD440_0000 => return Op::Hlt { imm: imm16 },
        _ => {}
    }
    // Hints (NOP, YIELD, ...) and barriers (DMB/DSB/ISB/CLREX): no-ops for a single core.
    if matches!(i & 0xFFFF_F01F, 0xD503_201F | 0xD503_301F) {
        return Op::Nop;
    }
    match i & 0xFFF0_0000 {
        0xD530_0000 => return Op::Mrs { rt: rd, reg: bits(i, 19, 5) as u16 },
        0xD510_0000 => return Op::Msr { rt: rd, reg: bits(i, 19, 5) as u16 },
        _ => {}
    }
    // SYS: cache maintenance (DC CVAU, IC IVAU, ...). Nothing to do: the
    // decode cache is kept coherent by stores.
    if i & 0xFFF8_0000 == 0xD508_0000 {
        return Op::Nop;
    }

    // ---------------- Exclusives, acquire/release, CAS ----------------
    if i & 0x3F00_0000 == 0x0800_0000 {
        let size = bits(i, 31, 30) as u8;
        let load = bit(i, 22);
        let rs = rm;
        let rt2 = bits(i, 14, 10) as u8;
        return match (bit(i, 23), bit(i, 21)) {
            (false, false) => Op::Excl { size, load, pair: false, rs, rt: rd, rt2, rn },
            (false, true) if size >= 2 => Op::Excl { size, load, pair: true, rs, rt: rd, rt2, rn },
            (true, false) => Op::Ldst {
                size,
                kind: if load { LdKind::Zext } else { LdKind::Store },
                rt: rd,
                rn,
                off: 0,
                idx: Index::Offset,
            },
            (true, true) if rt2 == 31 => Op::Cas { size, rs, rt: rd, rn },
            _ => und,
        };
    }
    // LSE atomics: LDADD/LDCLR/LDEOR/LDSET/LD{S,U}{MAX,MIN}/SWP.
    if i & 0x3F20_0C00 == 0x3820_0000 {
        let op = match (bit(i, 15), bits(i, 14, 12)) {
            (false, 0) => AtomicOp::Add,
            (false, 1) => AtomicOp::Clr,
            (false, 2) => AtomicOp::Eor,
            (false, 3) => AtomicOp::Set,
            (false, 4) => AtomicOp::Smax,
            (false, 5) => AtomicOp::Smin,
            (false, 6) => AtomicOp::Umax,
            (false, 7) => AtomicOp::Umin,
            (true, 0) => AtomicOp::Swp,
            _ => return und,
        };
        return Op::Atomic { size: bits(i, 31, 30) as u8, op, rs: rm, rt: rd, rn };
    }

    // ---------------- Loads and stores (integer registers only) ----------------
    if i & 0x3F00_0000 == 0x1800_0000 {
        let off = sext(bits(i, 23, 5) as u64, 19) << 2;
        return match bits(i, 31, 30) {
            0 => Op::LdrLit { size: 2, sext: false, rt: rd, off },
            1 => Op::LdrLit { size: 3, sext: false, rt: rd, off },
            2 => Op::LdrLit { size: 2, sext: true, rt: rd, off },
            _ => Op::Nop, // PRFM (literal)
        };
    }
    if i & 0x3E00_0000 == 0x2800_0000 {
        let load = bit(i, 22);
        let (size, sx) = match bits(i, 31, 30) {
            0 => (2, false),
            1 if load => (2, true),
            2 => (3, false),
            _ => return und,
        };
        let idx = match bits(i, 24, 23) {
            1 => Index::Post,
            3 => Index::Pre,
            _ => Index::Offset,
        };
        let off = sext(bits(i, 21, 15) as u64, 7) << size;
        return Op::Ldp { size, load, sext: sx, rt: rd, rt2: bits(i, 14, 10) as u8, rn, off, idx };
    }
    let size = bits(i, 31, 30);
    let opc = bits(i, 23, 22);
    if i & 0x3F00_0000 == 0x3900_0000 {
        if size == 3 && opc == 2 {
            return Op::Nop; // PRFM
        }
        let Some(kind) = ld_kind(size, opc) else { return und };
        let off = (bits(i, 21, 10) as i64) << size;
        return Op::Ldst { size: size as u8, kind, rt: rd, rn, off, idx: Index::Offset };
    }
    if i & 0x3F20_0000 == 0x3800_0000 {
        if size == 3 && opc == 2 {
            return Op::Nop; // PRFUM
        }
        let Some(kind) = ld_kind(size, opc) else { return und };
        let idx = match bits(i, 11, 10) {
            1 => Index::Post,
            3 => Index::Pre,
            _ => Index::Offset, // unscaled (LDUR/STUR) or unprivileged
        };
        let off = sext(bits(i, 20, 12) as u64, 9);
        return Op::Ldst { size: size as u8, kind, rt: rd, rn, off, idx };
    }
    if i & 0x3F20_0C00 == 0x3820_0800 {
        let option = bits(i, 15, 13);
        if option & 2 == 0 {
            return und;
        }
        if size == 3 && opc == 2 {
            return Op::Nop;
        }
        let Some(kind) = ld_kind(size, opc) else { return und };
        let amt = if bit(i, 12) { size as u8 } else { 0 };
        return Op::LdstReg { size: size as u8, kind, rt: rd, rn, rm, ext: extend_of(option), amt };
    }

    // ---------------- Data processing: register ----------------
    let imm6 = bits(i, 15, 10);
    if i & 0x1F00_0000 == 0x0A00_0000 {
        if !sf && imm6 > 31 {
            return und;
        }
        return Op::LogicShift {
            sf,
            op: logic_of(bits(i, 30, 29)),
            inv: bit(i, 21),
            rd,
            rn,
            rm,
            shift: shift_of(bits(i, 23, 22)),
            amt: imm6 as u8,
        };
    }
    if i & 0x1F20_0000 == 0x0B00_0000 {
        let sh = bits(i, 23, 22);
        if sh == 3 || (!sf && imm6 > 31) {
            return und;
        }
        return Op::AddSubShift { sf, sub: bit(i, 30), s: bit(i, 29), rd, rn, rm, shift: shift_of(sh), amt: imm6 as u8 };
    }
    if i & 0x1FE0_FC00 == 0x1A00_0000 {
        return Op::AddSubCarry { sf, sub: bit(i, 30), s: bit(i, 29), rd, rn, rm };
    }
    if i & 0x1F20_0000 == 0x0B20_0000 {
        let amt = bits(i, 12, 10);
        if bits(i, 23, 22) != 0 || amt > 4 {
            return und;
        }
        return Op::AddSubExt {
            sf,
            sub: bit(i, 30),
            s: bit(i, 29),
            rd,
            rn,
            rm,
            ext: extend_of(bits(i, 15, 13)),
            amt: amt as u8,
        };
    }
    if i & 0x1F00_0000 == 0x1B00_0000 {
        if bits(i, 30, 29) != 0 {
            return und;
        }
        let ra = bits(i, 14, 10) as u8;
        let o0 = bit(i, 15);
        return match (bits(i, 23, 21), sf) {
            (0, _) => Op::MulAdd { sf, sub: o0, rd, rn, rm, ra },
            (1, true) => Op::MulAddL { signed: true, sub: o0, rd, rn, rm, ra },
            (5, true) => Op::MulAddL { signed: false, sub: o0, rd, rn, rm, ra },
            (2, true) if !o0 => Op::MulHigh { signed: true, rd, rn, rm },
            (6, true) if !o0 => Op::MulHigh { signed: false, rd, rn, rm },
            _ => und,
        };
    }
    if i & 0x7FE0_0000 == 0x1AC0_0000 {
        return match bits(i, 15, 10) {
            2 => Op::Div { sf, signed: false, rd, rn, rm },
            3 => Op::Div { sf, signed: true, rd, rn, rm },
            8..=11 => Op::ShiftV { sf, shift: shift_of(bits(i, 11, 10)), rd, rn, rm },
            // (64-bit data only with sf = 1, smaller data only with sf = 0)
            op @ 16..=23 if ((op & 3) == 3) == sf => Op::Crc32 { castagnoli: op & 4 != 0, size: (op & 3) as u8, rd, rn, rm },
            _ => und,
        };
    }
    if i & 0x7FE0_0000 == 0x5AC0_0000 && rm == 0 {
        return match (bits(i, 15, 10), sf) {
            (0, _) => Op::Rbit { sf, rd, rn },
            (1, _) => Op::Rev { sf, bytes: 1, rd, rn },
            (2, _) => Op::Rev { sf, bytes: 2, rd, rn },
            (3, true) => Op::Rev { sf, bytes: 3, rd, rn },
            (4, _) => Op::Clz { sf, rd, rn },
            _ => und,
        };
    }
    if i & 0x3FE0_0000 == 0x1A80_0000 {
        let op2 = bits(i, 11, 10);
        if op2 > 1 {
            return und;
        }
        return Op::CondSel { sf, inv: bit(i, 30), inc: op2 == 1, cond: bits(i, 15, 12) as u8, rd, rn, rm };
    }
    if i & 0x3FE0_0410 == 0x3A40_0000 {
        return Op::CondCmp {
            sf,
            sub: bit(i, 30),
            imm: bit(i, 11),
            rn,
            rm,
            nzcv: (i & 15) as u8,
            cond: bits(i, 15, 12) as u8,
        };
    }

    match crate::simd::decode(i) {
        Some(s) => Op::Simd(s),
        None => und,
    }
}
