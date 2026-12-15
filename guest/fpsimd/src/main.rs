//! HyperFluid FP/SIMD guest test (AArch64, hardware float + NEON, opt-level 3).
//!
//! Prints `name=0x<hash>` for each shared workload (the host test recomputes
//! them natively and compares bit-for-bit), then runs Arm-specific checks
//! that the host cannot reproduce. Exit status = number of failed checks.

#![no_std]
#![no_main]

extern crate alloc;

#[path = "../../common/rt.rs"]
mod rt;
#[path = "../../common/workloads.rs"]
mod workloads;

use core::arch::asm;
use core::hint::black_box;

fn fmadd(a: f64, b: f64, c: f64) -> f64 {
    let r: f64;
    unsafe { asm!("fmadd {0:d}, {1:d}, {2:d}, {3:d}", out(vreg) r, in(vreg) a, in(vreg) b, in(vreg) c) };
    r
}

fn fsqrt_d(a: f64) -> f64 {
    let r: f64;
    unsafe { asm!("fsqrt {0:d}, {1:d}", out(vreg) r, in(vreg) a) };
    r
}

fn fsqrt_s(a: f32) -> f32 {
    let r: f32;
    unsafe { asm!("fsqrt {0:s}, {1:s}", out(vreg) r, in(vreg) a) };
    r
}

macro_rules! frint {
    ($name:ident, $insn:literal) => {
        fn $name(a: f64) -> f64 {
            let r: f64;
            unsafe { asm!(concat!($insn, " {0:d}, {1:d}"), out(vreg) r, in(vreg) a) };
            r
        }
    };
}
frint!(frintn, "frintn");
frint!(frinta, "frinta");
frint!(frintm, "frintm");
frint!(frintp, "frintp");
frint!(frintz, "frintz");

/// Software carry-less multiply (the reference for PMULL).
fn clmul(a: u64, b: u64) -> u128 {
    (0..64).filter(|i| b >> i & 1 != 0).fold(0u128, |r, i| r ^ ((a as u128) << i))
}

/// PMULL{2} on v0/v1 holding (lo, hi) halves; `insn` is the raw encoding
/// writing v2 (raw so no crypto target feature is needed to assemble).
fn pmull(insn: u32, a: (u64, u64), b: (u64, u64)) -> u128 {
    let (lo, hi): (u64, u64);
    unsafe {
        match insn {
            0x0e21_e002 => asm!("fmov d0, {a0}", "mov v0.d[1], {a1}", "fmov d1, {b0}", "mov v1.d[1], {b1}", ".inst 0x0e21e002", "mov {lo}, v2.d[0]", "mov {hi}, v2.d[1]",
                a0 = in(reg) a.0, a1 = in(reg) a.1, b0 = in(reg) b.0, b1 = in(reg) b.1, lo = out(reg) lo, hi = out(reg) hi, out("v0") _, out("v1") _, out("v2") _),
            0x4e21_e002 => asm!("fmov d0, {a0}", "mov v0.d[1], {a1}", "fmov d1, {b0}", "mov v1.d[1], {b1}", ".inst 0x4e21e002", "mov {lo}, v2.d[0]", "mov {hi}, v2.d[1]",
                a0 = in(reg) a.0, a1 = in(reg) a.1, b0 = in(reg) b.0, b1 = in(reg) b.1, lo = out(reg) lo, hi = out(reg) hi, out("v0") _, out("v1") _, out("v2") _),
            0x0ee1_e002 => asm!("fmov d0, {a0}", "mov v0.d[1], {a1}", "fmov d1, {b0}", "mov v1.d[1], {b1}", ".inst 0x0ee1e002", "mov {lo}, v2.d[0]", "mov {hi}, v2.d[1]",
                a0 = in(reg) a.0, a1 = in(reg) a.1, b0 = in(reg) b.0, b1 = in(reg) b.1, lo = out(reg) lo, hi = out(reg) hi, out("v0") _, out("v1") _, out("v2") _),
            _ => asm!("fmov d0, {a0}", "mov v0.d[1], {a1}", "fmov d1, {b0}", "mov v1.d[1], {b1}", ".inst 0x4ee1e002", "mov {lo}, v2.d[0]", "mov {hi}, v2.d[1]",
                a0 = in(reg) a.0, a1 = in(reg) a.1, b0 = in(reg) b.0, b1 = in(reg) b.1, lo = out(reg) lo, hi = out(reg) hi, out("v0") _, out("v1") _, out("v2") _),
        }
    }
    (hi as u128) << 64 | lo as u128
}

/// Per-byte carry-less products of two 8-byte groups, as PMULL .8H gives.
fn clmul8(a: u64, b: u64) -> u128 {
    (0..8).fold(0u128, |r, i| r | (clmul(a >> (8 * i) & 0xff, b >> (8 * i) & 0xff) << (16 * i)))
}

fn main(args: &[&str]) -> i32 {
    let seed = black_box(0x1234_5678u32 ^ args.len() as u32 ^ 1);
    let res = workloads::run_all(seed, black_box(0.03125f32), black_box(1.0f64));
    for (name, v) in workloads::NAMES.iter().zip(res) {
        println!("{name}={v:#018x}");
    }

    let mut failures = 0;
    let mut check = |name: &str, ok: bool| {
        println!("[{}] {name}", if ok { " ok " } else { "FAIL" });
        if !ok {
            failures += 1;
        }
    };
    let zero = black_box(0.0f64);
    check("0/0 gives the Arm default NaN (+0x7ff8...)", (zero / zero).to_bits() == 0x7ff8_0000_0000_0000);
    check("inf-inf gives the Arm default NaN (f32)", {
        let i = black_box(f32::INFINITY);
        (i - i).to_bits() == 0x7fc0_0000
    });
    check("NaN payload propagates through add", {
        let n = f64::from_bits(black_box(0x7ff8_0000_0000_1234));
        (n + 1.0).to_bits() == 0x7ff8_0000_0000_1234
    });
    let e = black_box(f64::from_bits(993u64 << 52)); // 2^-30
    check("fmadd is fused (single rounding)", fmadd(1.0 + e, 1.0 - e, -1.0) == -(e * e));
    check("fsqrt(2) double is correctly rounded", fsqrt_d(black_box(2.0)).to_bits() == 0x3ff6_a09e_667f_3bcd);
    check("fsqrt(2) single is correctly rounded", fsqrt_s(black_box(2.0)).to_bits() == 0x3fb5_04f3);
    let s = fsqrt_d(black_box(-1.0)).to_bits();
    check("fsqrt(-1) is the default NaN", s == 0x7ff8_0000_0000_0000);
    println!("    fsqrt(-1) bits = {s:#x}");
    let h = black_box(2.5);
    check("frintn/frinta/frintm/frintp/frintz on 2.5", [frintn(h), frinta(h), frintm(h), frintp(h), frintz(h)] == [2.0, 3.0, 2.0, 3.0, 2.0]);
    let nh = black_box(-2.5);
    check("frintn/frinta/frintm/frintp/frintz on -2.5", [frintn(nh), frinta(nh), frintm(nh), frintp(nh), frintz(nh)] == [-2.0, -3.0, -3.0, -2.0, -2.0]);
    check("fmaxnm(-0, +0) is +0", black_box(-0.0f64).max(black_box(0.0)).to_bits() == 0);
    let (a, b) = (black_box((0x8142_2418_ff00_a55a, 0x0123_4567_89ab_cdef)), black_box((0xfedc_ba98_7654_3210, 0xdead_beef_cafe_f00d)));
    check("PMULL .8H (8x8 carry-less, low halves)", pmull(0x0e21_e002, a, b) == clmul8(a.0, b.0));
    check("PMULL2 .8H (high halves)", pmull(0x4e21_e002, a, b) == clmul8(a.1, b.1));
    check("PMULL .1Q (64x64 -> 128)", pmull(0x0ee1_e002, a, b) == clmul(a.0, b.0));
    check("PMULL2 .1Q", pmull(0x4ee1_e002, a, b) == clmul(a.1, b.1));
    println!("{failures} checks failed");
    failures
}
