//! Deterministic numeric workloads shared by the AArch64 guest and the host test.
//!
//! They use only IEEE basic operations (+ - * /, comparisons, min/max,
//! int/float conversions), which are bit-exact on every conforming CPU, and
//! Rust never fuses `a * b + c`. So the host (x86-64) and HyperFluid running
//! the AArch64 build must produce identical results. NaN payloads are not
//! specified by Rust, so NaNs are canonicalized before hashing.
//!
//! The guest is built with NEON at opt-level 3: the loops below get
//! auto-vectorized into real SIMD code.

// Written to produce specific instructions (separate mul+add, maxnm+minnm), not idiomatic Rust.
#![allow(clippy::assign_op_pattern, clippy::manual_clamp)]

use core::fmt::Write;
use core::hint::black_box;

struct Hash(u64);
impl Hash {
    fn new() -> Self {
        Hash(0xcbf2_9ce4_8422_2325)
    }
    fn add(&mut self, v: u64) {
        for b in v.to_le_bytes() {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(0x100_0000_01b3);
        }
    }
    fn f64(&mut self, x: f64) {
        self.add(if x.is_nan() { 0x7ff8_dead } else { x.to_bits() });
    }
    fn f32(&mut self, x: f32) {
        self.add(if x.is_nan() { 0x7fc0_dead } else { x.to_bits() as u64 });
    }
}
impl Write for Hash {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for b in s.bytes() {
            self.add(b as u64);
        }
        Ok(())
    }
}

struct Rng(u32);
impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }
}

/// Escape-time Mandelbrot in f32: total iteration count.
fn mandel(scale: f32) -> u64 {
    let mut total = 0u64;
    for py in 0..48 {
        for px in 0..96 {
            let cx = px as f32 * scale - 2.0;
            let cy = py as f32 * (scale * 1.1) - 1.2;
            let (mut x, mut y) = (0f32, 0f32);
            let mut i = 0;
            while i < 300 && x * x + y * y <= 4.0 {
                let t = x * x - y * y + cx;
                y = 2.0 * x * y + cy;
                x = t;
                i += 1;
            }
            total += i as u64;
        }
    }
    total
}

/// Leibniz pi and harmonic series in f64.
fn series(n: u32) -> u64 {
    let mut pi = 0f64;
    let mut harm = 0f64;
    for k in 0..n {
        let d = (2 * k + 1) as f64;
        pi += if k % 2 == 0 { 4.0 / d } else { -4.0 / d };
        harm += 1.0 / (k + 1) as f64;
    }
    let mut h = Hash::new();
    h.f64(pi);
    h.f64(harm);
    h.f64(pi * harm / 3.0 - harm);
    h.0
}

/// Int <-> float conversions including saturation, NaN, infinities, subnormals.
fn conversions(k: f64) -> u64 {
    let vals = [
        0.0, -0.0, 1.5, -1.5, 2.5, -2.5, 0.49999999999999994, 1e20, -1e20, f64::NAN, f64::INFINITY,
        f64::NEG_INFINITY, 4294967296.5, -2147483649.0, 2147483647.9, f64::MIN_POSITIVE, 1e-310, 3.4e38, 3.5e38,
        9007199254740993.0, -9.223372036854776e18,
    ];
    let mut h = Hash::new();
    for &v in &vals {
        let v = black_box(v * k);
        h.add(v as i32 as u64);
        h.add(v as u32 as u64);
        h.add(v as i64 as u64);
        h.add(v as u64);
        h.f32(v as f32);
        let s = v as f32;
        h.add(s as i32 as u64);
        h.add(s as u64);
        h.f64(s as f64);
    }
    let ints: [u64; 8] = [0, 1, u64::MAX, i64::MIN as u64, 0xFFFF_FFFF, 0x8000_0000, 9007199254740993, 0x1234_5678_9abc_def1];
    for &i in &ints {
        let i = black_box(i);
        h.f64(i as f64);
        h.f32(i as f32);
        h.f64(i as i64 as f64);
        h.f32(i as i64 as f32);
        h.f64(i as u32 as f64);
        h.f32(i as i32 as f32);
    }
    h.0
}

/// Integer SIMD-friendly loops (auto-vectorized on AArch64).
fn vec_int(seed: u32) -> u64 {
    const N: usize = 1024;
    let mut r = Rng(seed);
    let mut a8 = [0u8; N];
    let mut b8 = [0u8; N];
    let mut a16 = [0i16; N];
    let mut b16 = [0i16; N];
    let mut a32 = [0i32; N];
    let mut b32 = [0i32; N];
    for i in 0..N {
        let v = r.next();
        a8[i] = v as u8;
        b8[i] = (v >> 8) as u8;
        a16[i] = (v >> 3) as i16;
        b16[i] = (v >> 13) as i16;
        a32[i] = v as i32;
        b32[i] = r.next() as i32;
    }
    let (a8, b8, a16, b16, a32, b32) = (black_box(a8), black_box(b8), black_box(a16), black_box(b16), black_box(a32), black_box(b32));
    let mut h = Hash::new();

    h.add(a8.iter().map(|&x| x as u32).sum::<u32>() as u64);
    h.add(a8.iter().zip(&b8).map(|(&x, &y)| x.abs_diff(y) as u32).sum::<u32>() as u64);
    let sat: [u8; N] = core::array::from_fn(|i| a8[i].saturating_add(b8[i]));
    h.add(sat.iter().map(|&x| x as u64).sum());
    let target = black_box(0x5a);
    h.add(a8.iter().filter(|&&x| x == target).count() as u64);
    h.add(a8.iter().position(|&x| x == target).unwrap_or(N) as u64);
    h.add(*a16.iter().max().unwrap() as u64);
    h.add(*a16.iter().min().unwrap() as u64);
    h.add(a16.iter().zip(&b16).fold(0i32, |s, (&x, &y)| s.wrapping_add(x as i32 * y as i32)) as u64);
    let mla: [i32; N] = core::array::from_fn(|i| a32[i].wrapping_mul(b32[i]).wrapping_add(a32[(i + 1) % N]));
    h.add(mla.iter().fold(0i32, |s, &x| s.wrapping_add(x)) as u64);
    let sh: [u32; N] = core::array::from_fn(|i| ((a32[i] as u32) >> 3) ^ ((b32[i] as u32) << 5) ^ (a32[i] >> 7) as u32);
    h.add(sh.iter().fold(0u32, |s, &x| s ^ x.rotate_left(3)) as u64);
    let minmax: [i32; N] = core::array::from_fn(|i| a32[i].max(b32[i]).min(1 << 29));
    h.add(minmax.iter().map(|&x| x as i64).sum::<i64>() as u64);
    let widened: [u16; N] = core::array::from_fn(|i| a8[i] as u16 * 3 + b8[i] as u16);
    h.add(widened.iter().map(|&x| x as u64).sum());
    let narrowed: [u8; N] = core::array::from_fn(|i| (a16[i] >> 4) as u8);
    h.add(narrowed.iter().map(|&x| x as u64 * 31).sum());
    h.0
}

/// f32 element-wise loops (vectorized: fmul/fadd/fmaxnm/fminnm/fabs/fcmp/ucvtf).
fn vec_f32(seed: u32) -> u64 {
    const N: usize = 512;
    let mut r = Rng(seed);
    let mut x = [0f32; N];
    let mut y = [0f32; N];
    for i in 0..N {
        x[i] = (r.next() % 20000) as f32 / 100.0 - 100.0;
        y[i] = (r.next() % 3000) as f32 * 0.25 - 300.0;
    }
    let (x, mut y) = (black_box(x), black_box(y));
    let a = black_box(1.75f32);
    for i in 0..N {
        y[i] = a * x[i] + y[i];
    }
    let clamped: [f32; N] = core::array::from_fn(|i| y[i].max(-50.0).min(50.0));
    let absneg: [f32; N] = core::array::from_fn(|i| -(x[i].abs()) * 0.5);
    let ratio: [f32; N] = core::array::from_fn(|i| x[i] / (y[i].abs() + 1.0));
    let from_u8: [f32; N] = core::array::from_fn(|i| (x[i] as u8) as f32 * (1.0 / 255.0));
    let to_i: [i32; N] = core::array::from_fn(|i| (y[i] * 3.0) as i32);
    let mut h = Hash::new();
    let mut s = 0f32;
    for i in 0..N {
        s += clamped[i] + absneg[i] + ratio[i] + from_u8[i];
        h.add(to_i[i] as u64);
    }
    h.f32(s);
    h.add(x.iter().zip(&y).filter(|(a, b)| a < b).count() as u64);
    h.0
}

/// f64 matrix multiply (4x4 repeated) plus max with NaN. (Signed-zero min/max is
/// unspecified in Rust, so it is checked only in the guest, against Arm rules.)
fn matrix(seed: u32) -> u64 {
    let mut r = Rng(seed);
    let mut m = [[0f64; 4]; 4];
    for row in m.iter_mut() {
        for v in row.iter_mut() {
            *v = (r.next() % 1000) as f64 / 997.0 - 0.5;
        }
    }
    let mut acc = black_box(m);
    for _ in 0..50 {
        let mut out = [[0f64; 4]; 4];
        for i in 0..4 {
            for j in 0..4 {
                let mut s = 0.0;
                for k in 0..4 {
                    s += acc[i][k] * m[k][j];
                }
                out[i][j] = s;
            }
        }
        acc = out;
    }
    let mut h = Hash::new();
    for row in &acc {
        for &v in row {
            h.f64(v);
        }
    }
    h.f64(f64::NAN.max(black_box(3.0)));
    h.0
}

/// Float formatting through core::fmt (Grisu/Dragon: heavy u64/u128 math).
fn formatting(k: f64) -> u64 {
    let mut h = Hash::new();
    for v in [0.1, 1.0 / 3.0, 1e300, 6.02214076e23, -0.0, 123456.789, 2.5e-308, f64::MAX] {
        let v = black_box(v * k);
        let _ = write!(h, "{v} {v:e} {v:.3} {:?}|", v as f32);
    }
    h.0
}

pub const NAMES: [&str; 7] = ["mandel", "series", "conversions", "vec_int", "vec_f32", "matrix", "formatting"];

/// All workloads with the default inputs (callers pass black-boxed inputs).
pub fn run_all(seed: u32, scale: f32, one: f64) -> [u64; 7] {
    [
        mandel(scale),
        series(20000 + (seed >> 31)),
        conversions(one),
        vec_int(seed),
        vec_f32(seed ^ 0x55),
        matrix(seed ^ 0x99),
        formatting(one),
    ]
}
