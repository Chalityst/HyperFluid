//! HyperFluid guest self-test: a freestanding AArch64 Linux program.
//!
//! Built by the real Rust/LLVM compiler, so it exercises the instruction mix
//! real Android binaries use (not hand-picked encodings). Every check is
//! verified inside the guest; the exit status is the number of failures.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::arch::{asm, naked_asm};
use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering};

// ---------------------------------------------------------------- syscalls

unsafe fn syscall3(n: u64, a: u64, b: u64, c: u64) -> i64 {
    let r: i64;
    asm!("svc 0", in("x8") n, inlateout("x0") a => r, in("x1") b, in("x2") c, options(nostack));
    r
}

fn write(fd: u64, buf: &[u8]) {
    unsafe { syscall3(64, fd, buf.as_ptr() as u64, buf.len() as u64) };
}

fn exit(code: i32) -> ! {
    unsafe { asm!("svc 0", in("x8") 94u64, in("x0") code as u64, options(noreturn, nostack)) }
}

fn brk(addr: u64) -> u64 {
    unsafe { syscall3(214, addr, 0, 0) as u64 }
}

struct Out;
impl Write for Out {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        write(1, s.as_bytes());
        Ok(())
    }
}

macro_rules! println {
    ($($t:tt)*) => {{ let _ = writeln!(Out, $($t)*); }};
}

// ---------------------------------------------------------------- heap (brk bump allocator)

struct BrkAlloc;
static HEAP_END: AtomicU64 = AtomicU64::new(0);
static HEAP_NEXT: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for BrkAlloc {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if HEAP_END.load(Ordering::Relaxed) == 0 {
            let b = brk(0);
            HEAP_NEXT.store(b, Ordering::Relaxed);
            HEAP_END.store(b, Ordering::Relaxed);
        }
        let start = (HEAP_NEXT.load(Ordering::Relaxed) + l.align() as u64 - 1) & !(l.align() as u64 - 1);
        let end = start + l.size() as u64;
        if end > HEAP_END.load(Ordering::Relaxed) {
            let want = (end + 0xffff) & !0xffff;
            if brk(want) != want {
                return core::ptr::null_mut();
            }
            HEAP_END.store(want, Ordering::Relaxed);
        }
        HEAP_NEXT.store(end, Ordering::Relaxed);
        start as *mut u8
    }
    unsafe fn dealloc(&self, _: *mut u8, _: Layout) {}
}

#[global_allocator]
static ALLOC: BrkAlloc = BrkAlloc;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    println!("PANIC: {info}");
    exit(101)
}

// ---------------------------------------------------------------- entry

#[unsafe(naked)]
#[no_mangle]
pub extern "C" fn _start() -> ! {
    naked_asm!("mov x0, sp", "bl {main}", main = sym start_main)
}

unsafe extern "C" fn start_main(sp: *const u64) -> ! {
    let argc = *sp as usize;
    let argv = sp.add(1) as *const *const u8;
    let mut args = Vec::new();
    for i in 0..argc {
        let p = *argv.add(i);
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        args.push(core::str::from_utf8(core::slice::from_raw_parts(p, n)).unwrap_or("?"));
    }
    exit(main(&args))
}

// ---------------------------------------------------------------- tests

#[inline(never)]
fn fib(n: u32) -> u64 {
    if n < 2 {
        n as u64
    } else {
        fib(n - 1) + fib(n - 2)
    }
}

fn prime_count(limit: usize) -> usize {
    let mut sieve = alloc::vec![true; limit];
    sieve[0] = false;
    sieve[1] = false;
    let mut i = 2;
    while i * i < limit {
        if sieve[i] {
            let mut j = i * i;
            while j < limit {
                sieve[j] = false;
                j += i;
            }
        }
        i += 1;
    }
    sieve.iter().filter(|&&p| p).count()
}

fn main(args: &[&str]) -> i32 {
    let mut failures = 0;
    let mut check = |name: &str, ok: bool| {
        println!("[{}] {name}", if ok { " ok " } else { "FAIL" });
        if !ok {
            failures += 1;
        }
    };

    println!("HyperFluid selftest: argc={} args={:?}", args.len(), args);

    check("recursive fib(24) == 46368", fib(24) == 46368);
    check("sieve: 2262 primes below 20000", prime_count(20000) == 2262);

    let mut seed = 12345u32;
    let mut v: Vec<u32> = (0..3000)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        })
        .collect();
    let sum_before: u64 = v.iter().map(|&x| x as u64).sum();
    v.sort_unstable();
    let sorted = v.windows(2).all(|w| w[0] <= w[1]);
    let sum_after: u64 = v.iter().map(|&x| x as u64).sum();
    check("sort_unstable of 3000 values", sorted && sum_before == sum_after);

    let a: u128 = 0xdead_beef_cafe_babe_1234_5678_9abc_def0;
    let q = a / 0x1_0000_0001;
    let r = a % 0x1_0000_0001;
    check("u128 divide/multiply round-trip", q * 0x1_0000_0001 + r == a && r < 0x1_0000_0001);
    check("i64 signed divide", (-7i64).wrapping_div(core::hint::black_box(2)) == -3);

    let text = "the quick brown fox jumps over the lazy dog the fox";
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for w in text.split_whitespace() {
        *counts.entry(w).or_default() += 1;
    }
    check("BTreeMap word count", counts["the"] == 3 && counts["fox"] == 2 && counts.len() == 8);

    let mut s = String::new();
    let _ = write!(s, "{:#x}|{:>6}|{:<4}|{:08.3}|{}", 48879, "pad", 7, -12i32, u64::MAX);
    check("core::fmt formatting", s == "0xbeef|   pad|7   |-0000012|18446744073709551615");

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    for _ in 0..1000 {
        COUNTER.fetch_add(3, Ordering::SeqCst);
    }
    let cas = COUNTER.compare_exchange(3000, 42, Ordering::AcqRel, Ordering::Acquire);
    check("atomics (exclusive load/store loops)", cas == Ok(3000) && COUNTER.load(Ordering::SeqCst) == 42);

    let tp: u64;
    unsafe {
        asm!("msr tpidr_el0, {0}", in(reg) 0x1234_5678u64);
        asm!("mrs {0}, tpidr_el0", out(reg) tp);
    }
    check("TLS register TPIDR_EL0", tp == 0x1234_5678);

    let mut uts = [0u8; 390];
    let ok = unsafe { syscall3(160, uts.as_mut_ptr() as u64, 0, 0) } == 0;
    check("uname reports aarch64", ok && &uts[4 * 65..4 * 65 + 7] == b"aarch64");

    let bits: u32 = (0..64u32).map(|i| (0x8000_0000_0000_0001u64.rotate_left(i)).count_ones()).sum();
    check("bit ops (rotate/popcount/clz)", bits == 128 && 1u64.leading_zeros() == 63 && 0x80u32.trailing_zeros() == 7);

    println!("{} checks failed", failures);
    failures
}
