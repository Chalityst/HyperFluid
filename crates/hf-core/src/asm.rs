//! A tiny AArch64 encoder for tests and benchmarks (no external toolchain needed).
//! Branch offsets are in bytes relative to the branch instruction.

pub const XZR: u32 = 31;
pub const SP: u32 = 31;

pub mod cond {
    pub const EQ: u32 = 0;
    pub const NE: u32 = 1;
    pub const HS: u32 = 2;
    pub const LO: u32 = 3;
    pub const GE: u32 = 10;
    pub const LT: u32 = 11;
    pub const GT: u32 = 12;
    pub const LE: u32 = 13;
}

fn sf(is64: bool) -> u32 {
    (is64 as u32) << 31
}
fn imm19(off: i64) -> u32 {
    (((off >> 2) as u32) & 0x7ffff) << 5
}

pub fn movz(rd: u32, imm16: u32, hw: u32) -> u32 {
    0xD280_0000 | (hw << 21) | (imm16 << 5) | rd
}
pub fn movk(rd: u32, imm16: u32, hw: u32) -> u32 {
    0xF280_0000 | (hw << 21) | (imm16 << 5) | rd
}
pub fn movn(rd: u32, imm16: u32, hw: u32) -> u32 {
    0x9280_0000 | (hw << 21) | (imm16 << 5) | rd
}
/// Load an arbitrary 64-bit constant with MOVZ + MOVK.
pub fn mov_imm(rd: u32, v: u64) -> Vec<u32> {
    let mut out = vec![movz(rd, (v & 0xffff) as u32, 0)];
    for hw in 1..4 {
        let part = ((v >> (16 * hw)) & 0xffff) as u32;
        if part != 0 {
            out.push(movk(rd, part, hw));
        }
    }
    out
}
pub fn mov(rd: u32, rm: u32) -> u32 {
    orr(true, rd, XZR, rm)
}
pub fn add_imm(is64: bool, rd: u32, rn: u32, imm12: u32) -> u32 {
    0x1100_0000 | sf(is64) | (imm12 << 10) | (rn << 5) | rd
}
pub fn sub_imm(is64: bool, rd: u32, rn: u32, imm12: u32) -> u32 {
    0x5100_0000 | sf(is64) | (imm12 << 10) | (rn << 5) | rd
}
pub fn subs_imm(is64: bool, rd: u32, rn: u32, imm12: u32) -> u32 {
    0x7100_0000 | sf(is64) | (imm12 << 10) | (rn << 5) | rd
}
pub fn cmp_imm(is64: bool, rn: u32, imm12: u32) -> u32 {
    subs_imm(is64, XZR, rn, imm12)
}
pub fn add(is64: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    0x0B00_0000 | sf(is64) | (rm << 16) | (rn << 5) | rd
}
pub fn sub(is64: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    0x4B00_0000 | sf(is64) | (rm << 16) | (rn << 5) | rd
}
pub fn subs(is64: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    0x6B00_0000 | sf(is64) | (rm << 16) | (rn << 5) | rd
}
pub fn cmp(is64: bool, rn: u32, rm: u32) -> u32 {
    subs(is64, XZR, rn, rm)
}
pub fn orr(is64: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    0x2A00_0000 | sf(is64) | (rm << 16) | (rn << 5) | rd
}
pub fn eor(is64: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    0x4A00_0000 | sf(is64) | (rm << 16) | (rn << 5) | rd
}
pub fn madd(is64: bool, rd: u32, rn: u32, rm: u32, ra: u32) -> u32 {
    0x1B00_0000 | sf(is64) | (rm << 16) | (ra << 10) | (rn << 5) | rd
}
pub fn msub(is64: bool, rd: u32, rn: u32, rm: u32, ra: u32) -> u32 {
    madd(is64, rd, rn, rm, ra) | (1 << 15)
}
pub fn mul(is64: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    madd(is64, rd, rn, rm, XZR)
}
pub fn udiv(is64: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    0x1AC0_0800 | sf(is64) | (rm << 16) | (rn << 5) | rd
}
/// CRC32{B,H,W,X} (`castagnoli`: CRC32C*); `size` = log2 of data bytes.
pub fn crc32(castagnoli: bool, size: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    0x1AC0_4000 | sf(size == 3) | (rm << 16) | ((castagnoli as u32) << 12) | (size << 10) | (rn << 5) | rd
}
pub fn sdiv(is64: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    0x1AC0_0C00 | sf(is64) | (rm << 16) | (rn << 5) | rd
}
pub fn csel(is64: bool, rd: u32, rn: u32, rm: u32, c: u32) -> u32 {
    0x1A80_0000 | sf(is64) | (rm << 16) | (c << 12) | (rn << 5) | rd
}
/// CSET rd, c  ==  CSINC rd, xzr, xzr, invert(c)
pub fn cset(is64: bool, rd: u32, c: u32) -> u32 {
    0x1A80_0400 | sf(is64) | (XZR << 16) | ((c ^ 1) << 12) | (XZR << 5) | rd
}
pub fn b(off: i64) -> u32 {
    0x1400_0000 | (((off >> 2) as u32) & 0x03ff_ffff)
}
pub fn bl(off: i64) -> u32 {
    0x9400_0000 | (((off >> 2) as u32) & 0x03ff_ffff)
}
pub fn b_cond(c: u32, off: i64) -> u32 {
    0x5400_0000 | imm19(off) | c
}
pub fn cbz(is64: bool, rt: u32, off: i64) -> u32 {
    0x3400_0000 | sf(is64) | imm19(off) | rt
}
pub fn cbnz(is64: bool, rt: u32, off: i64) -> u32 {
    0x3500_0000 | sf(is64) | imm19(off) | rt
}
pub fn ret() -> u32 {
    0xD65F_03C0
}
pub fn svc(imm: u32) -> u32 {
    0xD400_0001 | (imm << 5)
}
pub fn brk(imm: u32) -> u32 {
    0xD420_0000 | (imm << 5)
}
pub fn nop() -> u32 {
    0xD503_201F
}
/// ADR rd, pc+off
pub fn adr(rd: u32, off: i64) -> u32 {
    let imm = off as u32;
    0x1000_0000 | ((imm & 3) << 29) | (((imm >> 2) & 0x7ffff) << 5) | rd
}
/// LDR Xt, [Xn, #imm] (unsigned offset, multiple of 8)
pub fn ldr(rt: u32, rn: u32, imm: u32) -> u32 {
    0xF940_0000 | ((imm / 8) << 10) | (rn << 5) | rt
}
/// STR Xt, [Xn, #imm]
pub fn str(rt: u32, rn: u32, imm: u32) -> u32 {
    0xF900_0000 | ((imm / 8) << 10) | (rn << 5) | rt
}
/// STR Wt, [Xn, #imm]
pub fn str_w(rt: u32, rn: u32, imm: u32) -> u32 {
    0xB900_0000 | ((imm / 4) << 10) | (rn << 5) | rt
}
pub fn ldrb(rt: u32, rn: u32, imm: u32) -> u32 {
    0x3940_0000 | (imm << 10) | (rn << 5) | rt
}
pub fn strb(rt: u32, rn: u32, imm: u32) -> u32 {
    0x3900_0000 | (imm << 10) | (rn << 5) | rt
}
/// STP Xt, Xt2, [Xn, #off]!
pub fn stp_pre(rt: u32, rt2: u32, rn: u32, off: i32) -> u32 {
    0xA980_0000 | ((((off / 8) as u32) & 0x7f) << 15) | (rt2 << 10) | (rn << 5) | rt
}
/// LDP Xt, Xt2, [Xn], #off
pub fn ldp_post(rt: u32, rt2: u32, rn: u32, off: i32) -> u32 {
    0xA8C0_0000 | ((((off / 8) as u32) & 0x7f) << 15) | (rt2 << 10) | (rn << 5) | rt
}
/// Linux `exit(x0)`.
pub fn exit_seq() -> [u32; 2] {
    [movz(8, 93, 0), svc(0)]
}

pub fn to_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}
