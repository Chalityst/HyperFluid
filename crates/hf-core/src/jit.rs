//! ARM64 -> x86-64 translation (a JIT).
//!
//! Hot straight-line runs of guest code (a *block*: up to a branch, at most
//! [`MAX_BLOCK`] instructions, never crossing a page) are translated into
//! host x86-64 code once and then run directly.
//!
//! - Guest registers stay in [`crate::machine::Cpu`]: each translated
//!   instruction loads its operands from there and stores its result back.
//!   Every instruction boundary is therefore an exact guest state, so a
//!   fault in the middle of a block is as precise as in the interpreter.
//! - Loads and stores probe the memory's software TLB inline; only misses
//!   call into Rust ([`jit_read`], [`jit_write`]), which also report faults.
//! - Instructions without a translation call the interpreter for just that
//!   instruction ([`jit_exec`]), so every program runs correctly from the
//!   start and translations can be added one instruction kind at a time.
//! - Blocks hang off the page's decoded-instruction table
//!   ([`crate::memory`]): a write to the page drops them with the decoded
//!   instructions, so self-modifying code (ART's JIT) stays correct.
//!
//! Generated code follows the Windows x64 ABI and runs only there; on
//! other hosts the interpreter alone runs.

use crate::memory::SLOTS;

/// Longest block, in instructions.
pub const MAX_BLOCK: usize = 64;
/// Interpreted runs of a block's first instruction before it is translated
/// (a translation costs about as much as interpreting a few hundred
/// instructions, so code that runs only a few times stays interpreted).
pub const HOT: u8 = 32;
/// `heat` mark for an instruction where no block can start.
const NEVER: u8 = 255;

/// The blocks that start in one page.
pub struct JitPage {
    entry: [usize; SLOTS],
    epoch: [u32; SLOTS],
    heat: [u8; SLOTS],
    /// Instructions in the block (at most [`MAX_BLOCK`]).
    len: [u8; SLOTS],
}

impl JitPage {
    pub fn new() -> Box<Self> {
        Box::new(JitPage { entry: [0; SLOTS], epoch: [0; SLOTS], heat: [0; SLOTS], len: [0; SLOTS] })
    }

    pub fn clear(&mut self) {
        self.entry.fill(0);
        self.heat.fill(0);
    }

    /// The translated block at slot `i` and its length, if any (and still current).
    #[inline(always)]
    pub fn block(&self, i: usize) -> Option<(usize, u64)> {
        let e = self.entry[i];
        (e != 0 && self.epoch[i] == epoch()).then_some((e, self.len[i] as u64))
    }

    /// Count one interpreted run at slot `i`: true when it is time to
    /// translate.
    #[inline(always)]
    pub fn warm(&mut self, i: usize) -> bool {
        let h = self.heat[i];
        if h >= HOT {
            return h != NEVER;
        }
        self.heat[i] = h + 1;
        false
    }

    pub fn set(&mut self, i: usize, code: Option<(usize, u8)>) {
        match code {
            Some((c, len)) => {
                self.entry[i] = c;
                self.epoch[i] = epoch();
                self.len[i] = len;
            }
            None => self.heat[i] = NEVER,
        }
    }
}

/// `HF_JIT_STATS=1`: count where instructions run, reported by [`report`].
pub mod stats {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;

    thread_local! {
        pub static ON: bool = std::env::var_os("HF_JIT_STATS").is_some();
        pub static BLOCKS: Cell<u64> = const { Cell::new(0) };
        pub static IN_BLOCKS: Cell<u64> = const { Cell::new(0) };
        pub static COLD: Cell<u64> = const { Cell::new(0) };
        pub static COMPILED: Cell<u64> = const { Cell::new(0) };
        pub static COMPILE_NS: Cell<u64> = const { Cell::new(0) };
        pub static CODE_BYTES: Cell<u64> = const { Cell::new(0) };
        pub static FLUSHES: Cell<u64> = const { Cell::new(0) };
        pub static FALLBACK: RefCell<HashMap<String, u64>> = RefCell::new(HashMap::new());
    }

    pub fn on() -> bool {
        ON.with(|o| *o)
    }

    pub fn add(c: &'static std::thread::LocalKey<Cell<u64>>, n: u64) {
        c.with(|c| c.set(c.get() + n));
    }

    pub fn fallback(op: &crate::decode::Op) {
        if std::env::var_os("HF_JIT_STATS").is_some_and(|v| v != "2") {
            return;
        }
        let name = format!("{op:?}");
        let name = name.split([' ', '(', '{']).next().unwrap_or("").to_string();
        let name = match op {
            crate::decode::Op::Simd(s) => format!("Simd::{}", format!("{s:?}").split([' ', '(', '{']).next().unwrap_or("")),
            _ => name,
        };
        FALLBACK.with(|f| *f.borrow_mut().entry(name).or_default() += 1);
    }
}

/// The `HF_JIT_STATS` report (empty when off).
pub fn report() -> String {
    if !stats::on() {
        return String::new();
    }
    let g = |c: &'static std::thread::LocalKey<std::cell::Cell<u64>>| c.with(|c| c.get());
    let (blocks, inb, cold, comp) = (g(&stats::BLOCKS), g(&stats::IN_BLOCKS), g(&stats::COLD), g(&stats::COMPILED));
    let _fb: u64 = stats::FALLBACK.with(|f| f.borrow().values().sum());
    let mut s = format!(
        "[jit] {comp} blocks compiled in {:.1}s ({} MB of code, {} cache flushes); {blocks} block runs, {inb} instructions in blocks (avg {:.1}), {cold} interpreted cold\n",
        g(&stats::COMPILE_NS) as f64 / 1e9,
        g(&stats::CODE_BYTES) >> 20,
        g(&stats::FLUSHES),
        inb as f64 / blocks.max(1) as f64
    );
    let mut v: Vec<(String, u64)> = stats::FALLBACK.with(|f| f.borrow().iter().map(|(k, v)| (k.clone(), *v)).collect());
    v.sort_by_key(|e| std::cmp::Reverse(e.1));
    for (k, n) in v.iter().take(15) {
        s += &format!("[jit]   {n:>12} {k}\n");
    }
    s
}

static EPOCH: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

fn epoch() -> u32 {
    EPOCH.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether translation is on: `HF_JIT=0` turns it off.
pub fn enabled() -> bool {
    cfg!(all(windows, target_arch = "x86_64")) && std::env::var("HF_JIT").map_or(true, |v| v != "0")
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub use x64::{code_range, compile, BlockFn};

/// Where translated code lives (base, length in use), for profilers.
#[cfg(not(all(windows, target_arch = "x86_64")))]
pub fn code_range() -> Option<(usize, usize)> {
    None
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub fn compile(_: &mut crate::machine::Machine, _: u64) -> Option<(usize, u8)> {
    None
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod x64 {
    use super::*;
    use crate::decode::{BfmKind, Extend, Index, LdKind, LogicOp, MovKind, Op, Shift};
    use crate::machine::{Cpu, Fault, Machine};
    use crate::memory::Memory;
    use std::mem::offset_of;

    /// A translated block, called with the guest address it starts at
    /// (blocks are position-independent: a library's pages, and their
    /// blocks, are shared by processes that map it at different
    /// addresses). Returns 0 to go on (the PC is set), 1 when the machine
    /// must stop (`Machine::jit_exit` says why).
    pub type BlockFn = unsafe extern "C" fn(*mut Machine, u64) -> u64;

    // Host registers.
    const RAX: u8 = 0;
    const RCX: u8 = 1;
    const RDX: u8 = 2;
    const RBX: u8 = 3;
    const RSP: u8 = 4;
    const R8: u8 = 8;
    const R9: u8 = 9;
    const R10: u8 = 10;
    const R11: u8 = 11;
    /// The block's start address, for every PC-relative value.
    const R12: u8 = 12;

    // x86 condition codes.
    const CC_O: u8 = 0x0;
    const CC_B: u8 = 0x2;
    const CC_AE: u8 = 0x3;
    const CC_E: u8 = 0x4;
    const CC_NE: u8 = 0x5;
    const CC_A: u8 = 0x7;
    const CC_S: u8 = 0x8;

    // ALU opcodes (`op r/m, reg`) and their /digit for immediates.
    const ADD: (u8, u8) = (0x01, 0);
    const OR: (u8, u8) = (0x09, 1);
    const AND: (u8, u8) = (0x21, 4);
    const SUB: (u8, u8) = (0x29, 5);
    const XOR: (u8, u8) = (0x31, 6);
    const CMP: (u8, u8) = (0x39, 7);

    /// Field offsets in `Machine`.
    struct Off {
        x0: i32,
        pc: i32,
        n: i32,
        z: i32,
        c: i32,
        v: i32,
        tpidr: i32,
        retired: i32,
        flag: i32,
        rtlb: i32,
        wtlb: i32,
    }

    fn off() -> Off {
        let cpu = offset_of!(Machine, cpu);
        let mem = offset_of!(Machine, mem);
        Off {
            x0: (cpu + offset_of!(Cpu, x)) as i32,
            pc: (cpu + offset_of!(Cpu, pc)) as i32,
            n: (cpu + offset_of!(Cpu, n)) as i32,
            z: (cpu + offset_of!(Cpu, z)) as i32,
            c: (cpu + offset_of!(Cpu, c)) as i32,
            v: (cpu + offset_of!(Cpu, v)) as i32,
            tpidr: (cpu + offset_of!(Cpu, tpidr_el0)) as i32,
            retired: offset_of!(Machine, retired) as i32,
            flag: offset_of!(Machine, jit_flag) as i32,
            rtlb: (mem + offset_of!(Memory, rtlb)) as i32,
            wtlb: (mem + offset_of!(Memory, wtlb)) as i32,
        }
    }

    // ------------------------------------------------------------ encoder

    #[derive(Default)]
    struct Asm {
        b: Vec<u8>,
    }

    impl Asm {
        fn byte(&mut self, v: u8) {
            self.b.push(v);
        }
        fn d32(&mut self, v: i32) {
            self.b.extend(v.to_le_bytes());
        }
        fn rex(&mut self, w: bool, r: u8, b: u8, force: bool) {
            let v = 0x40 | (w as u8) << 3 | (r >> 3 & 1) << 2 | (b >> 3 & 1);
            if v != 0x40 || force {
                self.byte(v);
            }
        }
        /// `opcode reg, [base + disp]` (disp32 form).
        fn rm(&mut self, w: bool, op: &[u8], reg: u8, base: u8, disp: i32) {
            self.rex(w, reg, base, false);
            self.b.extend(op);
            self.byte(0x80 | (reg & 7) << 3 | (base & 7));
            if base & 7 == RSP {
                self.byte(0x24);
            }
            self.d32(disp);
        }
        /// `opcode reg, rm` with both registers.
        fn rr(&mut self, w: bool, op: &[u8], reg: u8, rm: u8, force: bool) {
            self.rex(w, reg, rm, force);
            self.b.extend(op);
            self.byte(0xc0 | (reg & 7) << 3 | (rm & 7));
        }

        fn ld(&mut self, r: u8, base: u8, disp: i32) {
            self.rm(true, &[0x8b], r, base, disp);
        }
        fn st(&mut self, r: u8, base: u8, disp: i32) {
            self.rm(true, &[0x89], r, base, disp);
        }
        fn mov(&mut self, w: bool, dst: u8, src: u8) {
            self.rr(w, &[0x89], src, dst, false);
        }
        fn imm(&mut self, r: u8, v: u64) {
            if v <= u32::MAX as u64 {
                self.rex(false, 0, r, false);
                self.byte(0xb8 + (r & 7));
                self.d32(v as u32 as i32);
            } else if v as i64 >= i32::MIN as i64 && v as i64 <= i32::MAX as i64 {
                self.rr(true, &[0xc7], 0, r, false);
                self.d32(v as i32);
            } else {
                self.rex(true, 0, r, false);
                self.byte(0xb8 + (r & 7));
                self.b.extend(v.to_le_bytes());
            }
        }
        fn alu(&mut self, w: bool, op: (u8, u8), dst: u8, src: u8) {
            self.rr(w, &[op.0], src, dst, false);
        }
        fn alu_i(&mut self, w: bool, op: (u8, u8), dst: u8, v: i32) {
            self.rr(w, &[0x81], op.1, dst, false);
            self.d32(v);
        }
        /// Shift by a constant: digit 4 SHL, 5 SHR, 7 SAR, 1 ROR.
        fn shift_i(&mut self, w: bool, digit: u8, r: u8, n: u8) {
            if n != 0 {
                self.rr(w, &[0xc1], digit, r, false);
                self.byte(n);
            }
        }
        fn shift_cl(&mut self, w: bool, digit: u8, r: u8) {
            self.rr(w, &[0xd3], digit, r, false);
        }
        fn not(&mut self, w: bool, r: u8) {
            self.rr(w, &[0xf7], 2, r, false);
        }
        fn imul(&mut self, w: bool, dst: u8, src: u8) {
            self.rr(w, &[0x0f, 0xaf], dst, src, false);
        }
        fn test(&mut self, w: bool, a: u8, b: u8) {
            self.rr(w, &[0x85], b, a, false);
        }
        fn cmov(&mut self, cc: u8, dst: u8, src: u8) {
            self.rr(true, &[0x0f, 0x40 + cc], dst, src, false);
        }
        fn setcc_m(&mut self, cc: u8, disp: i32) {
            self.rm(false, &[0x0f, 0x90 + cc], 0, RBX, disp);
        }
        fn store_byte(&mut self, disp: i32, v: u8) {
            self.rm(false, &[0xc6], 0, RBX, disp);
            self.byte(v);
        }
        fn load_byte(&mut self, r: u8, disp: i32) {
            self.rm(false, &[0x0f, 0xb6], r, RBX, disp);
        }
        fn bt(&mut self, r: u8, bit: u8) {
            self.rr(true, &[0x0f, 0xba], 4, r, false);
            self.byte(bit);
        }
        fn bswap(&mut self, w: bool, r: u8) {
            self.rex(w, 0, r, false);
            self.byte(0x0f);
            self.byte(0xc8 + (r & 7));
        }
        fn lzcnt(&mut self, w: bool, dst: u8, src: u8) {
            self.byte(0xf3);
            self.rr(w, &[0x0f, 0xbd], dst, src, false);
        }
        /// Sign- or zero-extend register `r` in place from `bytes` (1, 2, 4).
        fn ext(&mut self, r: u8, bytes: u8, signed: bool, to64: bool) {
            match (bytes, signed) {
                (1, false) => self.rr(false, &[0x0f, 0xb6], r, r, true),
                (2, false) => self.rr(false, &[0x0f, 0xb7], r, r, false),
                (4, false) => self.mov(false, r, r),
                (1, true) => self.rr(to64, &[0x0f, 0xbe], r, r, true),
                (2, true) => self.rr(to64, &[0x0f, 0xbf], r, r, false),
                (4, true) if to64 => self.rr(true, &[0x63], r, r, false),
                _ => {}
            }
        }
        fn jcc(&mut self, cc: u8) -> usize {
            self.b.extend([0x0f, 0x80 + cc]);
            self.d32(0);
            self.b.len()
        }
        fn jmp(&mut self) -> usize {
            self.byte(0xe9);
            self.d32(0);
            self.b.len()
        }
        /// A jump back to `target`.
        fn jmp_to(&mut self, target: usize) {
            let rel = target as i64 - (self.b.len() as i64 + 5);
            self.byte(0xe9);
            self.d32(rel as i32);
        }
        /// Point the jump ending at `at` here.
        fn here(&mut self, at: usize) {
            let rel = (self.b.len() - at) as i32;
            self.b[at - 4..at].copy_from_slice(&rel.to_le_bytes());
        }
        fn call(&mut self, f: usize) {
            self.imm(RAX, f as u64);
            self.b.extend([0xff, 0xd0]);
        }
    }

    // ------------------------------------------------------------ helpers

    /// Interpret the one instruction at `pc`: 0 when it completed and the
    /// block goes on, 1 when the machine must stop.
    unsafe extern "C" fn jit_exec(m: *mut Machine, pc: u64) -> u64 {
        let m = unsafe { &mut *m };
        m.cpu.pc = pc;
        let r = m.fetch_op(pc).and_then(|op| {
            if stats::on() {
                stats::fallback(&op);
            }
            m.exec_op(op, pc)
        });
        match r {
            Ok(None) => 0,
            Ok(Some(e)) => {
                m.retired += 1;
                m.jit_exit = Some(Ok(e));
                1
            }
            Err(f) => {
                m.jit_exit = Some(Err(f));
                1
            }
        }
    }

    /// A load that missed the TLB (the PC is set).
    unsafe extern "C" fn jit_read(m: *mut Machine, addr: u64, size: u64) -> u64 {
        let m = unsafe { &mut *m };
        match m.mem.read(addr, size as u8) {
            Ok(v) => v,
            Err(a) => {
                m.jit_exit = Some(Err(Fault::Unmapped { addr: a, pc: m.cpu.pc }));
                m.jit_flag = 1;
                0
            }
        }
    }

    /// A store that missed the TLB (the PC is set).
    unsafe extern "C" fn jit_write(m: *mut Machine, addr: u64, size: u64, v: u64) {
        let m = unsafe { &mut *m };
        if let Err(a) = m.mem.write(addr, size as u8, v) {
            m.jit_exit = Some(Err(Fault::Unmapped { addr: a, pc: m.cpu.pc }));
            m.jit_flag = 1;
        }
    }

    // ------------------------------------------------------------ code cache

    struct Cache {
        base: *mut u8,
        size: usize,
        used: usize,
        committed: usize,
    }

    /// Address space reserved for code, committed in [`CHUNK`]s as it fills.
    const CACHE: usize = 4 << 30;
    const CHUNK: usize = 16 << 20;

    thread_local! {
        static CODE: std::cell::RefCell<Option<Cache>> = const { std::cell::RefCell::new(None) };
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualAlloc(addr: *mut std::ffi::c_void, size: usize, kind: u32, prot: u32) -> *mut std::ffi::c_void;
    }

    /// The code cache's address range in use.
    pub fn code_range() -> Option<(usize, usize)> {
        CODE.with(|c| c.borrow().as_ref().map(|c| (c.base as usize, c.used)))
    }

    /// Copy `code` into executable memory.
    fn install(code: &[u8]) -> Option<usize> {
        CODE.with(|c| {
            let mut c = c.borrow_mut();
            if c.is_none() {
                // MEM_RESERVE, PAGE_EXECUTE_READWRITE
                let p = unsafe { VirtualAlloc(std::ptr::null_mut(), CACHE, 0x2000, 0x40) } as *mut u8;
                if p.is_null() {
                    return None;
                }
                *c = Some(Cache { base: p, size: CACHE, used: 0, committed: 0 });
            }
            let c = c.as_mut().unwrap();
            let len = code.len().next_multiple_of(16);
            if c.used + len > c.size {
                // Full: every block so far is forgotten and the space reused.
                EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                stats::add(&stats::FLUSHES, 1);
                c.used = 0;
            }
            while c.used + len > c.committed {
                // MEM_COMMIT the next chunk.
                let p = unsafe { VirtualAlloc(c.base.add(c.committed) as *mut std::ffi::c_void, CHUNK, 0x1000, 0x40) };
                if p.is_null() {
                    return None;
                }
                c.committed += CHUNK;
            }
            let at = unsafe { c.base.add(c.used) };
            unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), at, code.len()) };
            c.used += len;
            Some(at as usize)
        })
    }

    // ------------------------------------------------------------ translation

    struct Tr {
        a: Asm,
        o: Off,
        /// Jumps to the stop path, with the instructions retired before.
        exits: Vec<(usize, u32)>,
        /// Jumps to the normal end, with the instructions retired.
        ends: Vec<(usize, u32)>,
        /// TLB-miss paths, emitted after the block's hot code.
        cold: Vec<Cold>,
        lzcnt: bool,
        /// The guest address the block was translated at.
        start: u64,
    }

    /// A load or store's slow path: where the misses jump from, where the
    /// hot code goes on, and what to call.
    struct Cold {
        from: Vec<usize>,
        resume: usize,
        pc: u64,
        size: u8,
        write: bool,
        k: u32,
    }

    /// Scratch stack slots (above the callee's 32-byte shadow space).
    const SPILL: i32 = 32;
    /// The stack frame: shadow space and scratch slots, keeping the stack
    /// 16-byte aligned after `push rbx; push r12`.
    const FRAME: i32 = 72;

    impl Tr {
        fn x(&self, r: u8) -> i32 {
            self.o.x0 + 8 * r as i32
        }
        /// Rn as a source where 31 is XZR.
        fn ldx(&mut self, dst: u8, r: u8) {
            if r == 31 {
                self.a.alu(false, XOR, dst, dst);
            } else {
                self.a.ld(dst, RBX, self.x(r));
            }
        }
        /// Rn as a source where 31 is SP.
        fn ldsp(&mut self, dst: u8, r: u8) {
            self.a.ld(dst, RBX, self.x(r));
        }
        /// Write Rd (31: XZR, discarded); 32-bit results are zero-extended.
        fn stx(&mut self, src: u8, r: u8, sf: bool) {
            if r == 31 {
                return;
            }
            if !sf {
                self.a.mov(false, src, src);
            }
            self.a.st(src, RBX, self.x(r));
        }
        /// Write Rd where 31 is SP.
        fn stsp(&mut self, src: u8, r: u8, sf: bool) {
            if !sf {
                self.a.mov(false, src, src);
            }
            self.a.st(src, RBX, self.x(r));
        }
        /// `dst` = guest address `v`, relative to where the block runs.
        fn pcv(&mut self, dst: u8, v: u64) {
            let d = v.wrapping_sub(self.start) as i64;
            if d >= i32::MIN as i64 && d <= i32::MAX as i64 {
                self.a.rm(true, &[0x8d], dst, R12, d as i32); // lea dst, [r12 + d]
            } else {
                self.a.imm(dst, d as u64);
                self.a.alu(true, ADD, dst, R12);
            }
        }
        fn set_pc(&mut self, v: u64) {
            self.pcv(RAX, v);
            self.a.st(RAX, RBX, self.o.pc);
        }
        fn flags_arith(&mut self, sub: bool) {
            self.a.setcc_m(CC_S, self.o.n);
            self.a.setcc_m(CC_E, self.o.z);
            self.a.setcc_m(if sub { CC_AE } else { CC_B }, self.o.c);
            self.a.setcc_m(CC_O, self.o.v);
        }
        fn flags_logic(&mut self) {
            self.a.setcc_m(CC_S, self.o.n);
            self.a.setcc_m(CC_E, self.o.z);
            self.a.store_byte(self.o.c, 0);
            self.a.store_byte(self.o.v, 0);
        }
        /// EAX = the ARM condition (0 or 1); uses ECX.
        fn cond(&mut self, cond: u8) {
            let o = &self.o;
            let (n, z, c, v) = (o.n, o.z, o.c, o.v);
            match cond >> 1 {
                0 => self.a.load_byte(RAX, z),
                1 => self.a.load_byte(RAX, c),
                2 => self.a.load_byte(RAX, n),
                3 => self.a.load_byte(RAX, v),
                4 => {
                    self.a.load_byte(RAX, c);
                    self.a.load_byte(RCX, z);
                    self.a.alu_i(false, XOR, RCX, 1);
                    self.a.alu(false, AND, RAX, RCX);
                }
                5 | 6 => {
                    self.a.load_byte(RAX, n);
                    self.a.load_byte(RCX, v);
                    self.a.alu(false, XOR, RAX, RCX);
                    self.a.alu_i(false, XOR, RAX, 1);
                    if cond >> 1 == 6 {
                        self.a.load_byte(RCX, z);
                        self.a.alu_i(false, XOR, RCX, 1);
                        self.a.alu(false, AND, RAX, RCX);
                    }
                }
                _ => self.a.imm(RAX, 1),
            }
            if cond & 1 == 1 && cond != 15 {
                self.a.alu_i(false, XOR, RAX, 1);
            }
        }
        fn shift(&mut self, sf: bool, r: u8, sh: Shift, amt: u8) {
            let digit = match sh {
                Shift::Lsl => 4,
                Shift::Lsr => 5,
                Shift::Asr => 7,
                Shift::Ror => 1,
            };
            self.a.shift_i(sf, digit, r, amt);
        }
        fn extend(&mut self, r: u8, ext: Extend, amt: u8) {
            match ext {
                Extend::Uxtb => self.a.ext(r, 1, false, true),
                Extend::Uxth => self.a.ext(r, 2, false, true),
                Extend::Uxtw => self.a.ext(r, 4, false, true),
                Extend::Sxtb => self.a.ext(r, 1, true, true),
                Extend::Sxth => self.a.ext(r, 2, true, true),
                Extend::Sxtw => self.a.ext(r, 4, true, true),
                Extend::Uxtx | Extend::Sxtx => {}
            }
            self.a.shift_i(true, 4, r, amt);
        }
        fn stop_if_flag(&mut self, k: u32) {
            self.a.rm(false, &[0x80], 7, RBX, self.o.flag);
            self.a.byte(0);
            let j = self.a.jcc(CC_NE);
            self.exits.push((j, k));
        }

        /// Load `1 << size` bytes from the address in RDX into RAX
        /// (zero-extended). `k`: instructions retired before this one.
        fn load(&mut self, size: u8, pc: u64, k: u32) {
            let from = self.tlb(size, false);
            match size {
                0 => self.a.rm(false, &[0x0f, 0xb6], RAX, R10, 0),
                1 => self.a.rm(false, &[0x0f, 0xb7], RAX, R10, 0),
                2 => self.a.rm(false, &[0x8b], RAX, R10, 0),
                _ => self.a.rm(true, &[0x8b], RAX, R10, 0),
            }
            self.cold.push(Cold { from, resume: self.a.b.len(), pc, size, write: false, k });
        }

        /// The slow paths, out of line.
        fn emit_cold(&mut self) {
            for c in std::mem::take(&mut self.cold) {
                for j in c.from {
                    self.a.here(j);
                }
                self.set_pc_keep_rdx(c.pc);
                self.a.mov(true, RCX, RBX);
                self.a.imm(R8, c.size as u64);
                self.a.call(if c.write { jit_write as *const () as usize } else { jit_read as *const () as usize });
                self.stop_if_flag(c.k);
                self.a.jmp_to(c.resume);
            }
        }

        /// Store the low `1 << size` bytes of R9 at the address in RDX.
        fn store(&mut self, size: u8, pc: u64, k: u32) {
            let from = self.tlb(size, true);
            match size {
                0 => self.a.rm(false, &[0x88], R9, R10, 0),
                1 => {
                    self.a.byte(0x66);
                    self.a.rm(false, &[0x89], R9, R10, 0);
                }
                2 => self.a.rm(false, &[0x89], R9, R10, 0),
                _ => self.a.rm(true, &[0x89], R9, R10, 0),
            }
            self.cold.push(Cold { from, resume: self.a.b.len(), pc, size, write: true, k });
        }

        fn set_pc_keep_rdx(&mut self, pc: u64) {
            self.pcv(RCX, pc);
            self.a.st(RCX, RBX, self.o.pc);
        }

        /// The inline TLB probe for the address in RDX: on a hit R10 points
        /// at the bytes; returns the jumps taken on a miss.
        fn tlb(&mut self, size: u8, write: bool) -> Vec<usize> {
            let a = &mut self.a;
            a.mov(true, RAX, RDX);
            a.shift_i(true, 4, RAX, 8);
            a.shift_i(true, 5, RAX, 8); // the top byte is a tag
            a.mov(true, RCX, RAX);
            a.shift_i(true, 5, RCX, 12); // vpn
            a.mov(false, R10, RCX);
            a.alu_i(false, AND, R10, (crate::memory::TLB - 1) as i32);
            a.shift_i(true, 4, R10, 4);
            a.ld(R11, RBX, if write { self.o.wtlb } else { self.o.rtlb });
            a.alu(true, ADD, R11, R10);
            a.rm(true, &[0x39], RCX, R11, 0); // cmp [entry.vpn], vpn
            let miss = a.jcc(CC_NE);
            a.mov(false, R10, RAX);
            a.alu_i(false, AND, R10, 0xfff);
            a.alu_i(false, CMP, R10, 4096 - (1 << size));
            let cross = a.jcc(CC_A);
            a.rm(true, &[0x03], R10, R11, 8); // + entry.ptr
            vec![miss, cross]
        }

        /// Interpret the instruction at `pc` (no translation for it).
        fn fallback(&mut self, pc: u64, k: u32) {
            self.a.mov(true, RCX, RBX);
            self.pcv(RDX, pc);
            self.a.call(jit_exec as *const () as usize);
            self.a.test(true, RAX, RAX);
            let j = self.a.jcc(CC_NE);
            self.exits.push((j, k));
        }

        /// End the block: the PC is set, `n` instructions retired.
        fn end(&mut self, n: u32) {
            let j = self.a.jmp();
            self.ends.push((j, n));
        }

        /// End with a two-way branch on x86 condition `cc`.
        fn branch(&mut self, cc: u8, target: u64, next: u64, n: u32) {
            let taken = self.a.jcc(cc);
            self.set_pc(next);
            self.end(n);
            self.a.here(taken);
            self.set_pc(target);
            self.end(n);
        }

        /// The base register update and address of a load/store with
        /// `idx`: RDX = address, [SPILL] = updated base.
        fn address(&mut self, rn: u8, off: i64, idx: Index) {
            self.ldsp(RDX, rn);
            if idx != Index::Offset {
                self.a.mov(true, RAX, RDX);
                self.a.alu_i(true, ADD, RAX, off as i32);
                self.a.st(RAX, RSP, SPILL);
            }
            if idx != Index::Post {
                self.a.alu_i(true, ADD, RDX, off as i32);
            }
        }
        fn writeback(&mut self, rn: u8, idx: Index) {
            if idx != Index::Offset {
                self.a.ld(RAX, RSP, SPILL);
                self.a.st(RAX, RBX, self.x(rn));
            }
        }
        /// RAX holds a zero-extended load of `size`: apply `kind`.
        fn load_ext(&mut self, size: u8, kind: LdKind) {
            if size < 3 {
                match kind {
                    LdKind::Sext64 => self.a.ext(RAX, 1 << size, true, true),
                    LdKind::Sext32 => self.a.ext(RAX, 1 << size, true, false),
                    _ => {}
                }
            }
        }

        /// Translate one instruction; true when it ends the block.
        fn op(&mut self, op: Op, pc: u64, k: u32) -> bool {
            let next = pc.wrapping_add(4);
            let n = k + 1;
            match op {
                Op::Nop => {}
                Op::MovWide { sf, kind, rd, imm16, hw } => {
                    let sh = 16 * hw as u32;
                    let imm = (imm16 as u64) << sh;
                    match kind {
                        MovKind::Z => self.a.imm(RAX, imm),
                        MovKind::N => self.a.imm(RAX, if sf { !imm } else { !imm & 0xffff_ffff }),
                        MovKind::K => {
                            self.ldx(RAX, rd);
                            self.a.imm(RCX, !(0xffffu64 << sh));
                            self.a.alu(true, AND, RAX, RCX);
                            self.a.imm(RCX, imm);
                            self.a.alu(true, OR, RAX, RCX);
                        }
                    }
                    self.stx(RAX, rd, sf);
                }
                Op::Adr { rd, page, imm } => {
                    let base = if page { pc & !0xfff } else { pc };
                    self.pcv(RAX, base.wrapping_add(imm as u64));
                    self.stx(RAX, rd, true);
                }
                Op::AddSubImm { sf, sub, s, rd, rn, imm } => {
                    self.ldsp(RAX, rn);
                    self.a.alu_i(sf, if sub { SUB } else { ADD }, RAX, imm as i32);
                    if s {
                        self.flags_arith(sub);
                        self.stx(RAX, rd, sf);
                    } else {
                        self.stsp(RAX, rd, sf);
                    }
                }
                Op::AddSubShift { sf, sub, s, rd, rn, rm, shift, amt } => {
                    self.ldx(RAX, rn);
                    self.ldx(RCX, rm);
                    self.shift(sf, RCX, shift, amt);
                    self.a.alu(sf, if sub { SUB } else { ADD }, RAX, RCX);
                    if s {
                        self.flags_arith(sub);
                    }
                    self.stx(RAX, rd, sf);
                }
                Op::AddSubExt { sf, sub, s, rd, rn, rm, ext, amt } => {
                    self.ldsp(RAX, rn);
                    self.ldx(RCX, rm);
                    self.extend(RCX, ext, amt);
                    self.a.alu(sf, if sub { SUB } else { ADD }, RAX, RCX);
                    if s {
                        self.flags_arith(sub);
                        self.stx(RAX, rd, sf);
                    } else {
                        self.stsp(RAX, rd, sf);
                    }
                }
                Op::LogicImm { sf, op, rd, rn, imm } => {
                    self.ldx(RAX, rn);
                    self.a.imm(RCX, if sf { imm } else { imm & 0xffff_ffff });
                    self.a.alu(sf, logic(op), RAX, RCX);
                    if op == LogicOp::Ands {
                        self.flags_logic();
                        self.stx(RAX, rd, sf);
                    } else {
                        self.stsp(RAX, rd, sf);
                    }
                }
                Op::LogicShift { sf, op, inv, rd, rn, rm, shift, amt } => {
                    self.ldx(RAX, rn);
                    self.ldx(RCX, rm);
                    self.shift(sf, RCX, shift, amt);
                    if inv {
                        self.a.not(sf, RCX);
                    }
                    self.a.alu(sf, logic(op), RAX, RCX);
                    if op == LogicOp::Ands {
                        self.flags_logic();
                    }
                    self.stx(RAX, rd, sf);
                }
                Op::Bfm { sf, kind, rd, rn, immr, imms, wmask, tmask } => {
                    self.ldx(RAX, rn);
                    if kind == BfmKind::Insert {
                        self.ldx(RCX, rd);
                    } else {
                        self.a.alu(false, XOR, RCX, RCX);
                    }
                    self.a.mov(true, RDX, RAX);
                    self.a.shift_i(sf, 1, RDX, immr);
                    // bot = (dst & !wmask) | (rot & wmask)
                    self.a.imm(R8, !wmask);
                    self.a.alu(true, AND, R8, RCX);
                    self.a.imm(R9, wmask);
                    self.a.alu(true, AND, RDX, R9);
                    self.a.alu(true, OR, RDX, R8);
                    // top: copies of the sign bit, or dst
                    if kind == BfmKind::Signed {
                        self.a.mov(true, R10, RAX);
                        self.a.shift_i(true, 4, R10, 63 - imms);
                        self.a.shift_i(true, 7, R10, 63);
                    } else {
                        self.a.mov(true, R10, RCX);
                    }
                    self.a.imm(R8, !tmask);
                    self.a.alu(true, AND, R10, R8);
                    self.a.imm(R9, tmask);
                    self.a.alu(true, AND, RDX, R9);
                    self.a.alu(true, OR, RDX, R10);
                    self.stx(RDX, rd, sf);
                }
                Op::B { link, off } => {
                    if link {
                        self.pcv(RAX, next);
                        self.a.st(RAX, RBX, self.x(30));
                    }
                    self.set_pc(pc.wrapping_add(off as u64));
                    self.end(n);
                    return true;
                }
                Op::BCond { cond, off } => {
                    self.cond(cond);
                    self.a.test(false, RAX, RAX);
                    self.branch(CC_NE, pc.wrapping_add(off as u64), next, n);
                    return true;
                }
                Op::Cbz { sf, nz, rt, off } => {
                    self.ldx(RAX, rt);
                    self.a.test(sf, RAX, RAX);
                    self.branch(if nz { CC_NE } else { CC_E }, pc.wrapping_add(off as u64), next, n);
                    return true;
                }
                Op::Tbz { nz, rt, bit, off } => {
                    self.ldx(RAX, rt);
                    self.a.bt(RAX, bit);
                    self.branch(if nz { CC_B } else { CC_AE }, pc.wrapping_add(off as u64), next, n);
                    return true;
                }
                Op::BrReg { rn, link } => {
                    self.ldx(RDX, rn);
                    if link {
                        self.pcv(RAX, next);
                        self.a.st(RAX, RBX, self.x(30));
                    }
                    self.a.st(RDX, RBX, self.o.pc);
                    self.end(n);
                    return true;
                }
                Op::Ldst { size, kind, rt, rn, off, idx } => {
                    self.address(rn, off, idx);
                    if kind == LdKind::Store {
                        self.ldx(R9, rt);
                        self.store(size, pc, k);
                    } else {
                        self.load(size, pc, k);
                        self.load_ext(size, kind);
                        self.stx(RAX, rt, true);
                    }
                    self.writeback(rn, idx);
                }
                Op::LdstReg { size, kind, rt, rn, rm, ext, amt } => {
                    self.ldx(RCX, rm);
                    self.extend(RCX, ext, amt);
                    self.ldsp(RDX, rn);
                    self.a.alu(true, ADD, RDX, RCX);
                    if kind == LdKind::Store {
                        self.ldx(R9, rt);
                        self.store(size, pc, k);
                    } else {
                        self.load(size, pc, k);
                        self.load_ext(size, kind);
                        self.stx(RAX, rt, true);
                    }
                }
                Op::LdrLit { size, sext, rt, off } => {
                    self.pcv(RDX, pc.wrapping_add(off as u64));
                    self.load(size, pc, k);
                    if sext {
                        self.load_ext(size, LdKind::Sext64);
                    }
                    self.stx(RAX, rt, true);
                }
                Op::Ldp { size, load, sext, rt, rt2, rn, off, idx } => {
                    self.address(rn, off, idx);
                    self.a.st(RDX, RSP, SPILL + 8);
                    if load {
                        self.load(size, pc, k);
                        self.a.st(RAX, RSP, SPILL + 16);
                        self.a.ld(RDX, RSP, SPILL + 8);
                        self.a.alu_i(true, ADD, RDX, 1 << size);
                        self.load(size, pc, k);
                        let kind = if sext { LdKind::Sext64 } else { LdKind::Zext };
                        self.load_ext(size, kind);
                        self.a.mov(true, R8, RAX);
                        self.a.ld(RAX, RSP, SPILL + 16);
                        self.load_ext(size, kind);
                        self.stx(RAX, rt, true);
                        self.stx(R8, rt2, true);
                    } else {
                        self.ldx(R9, rt);
                        self.store(size, pc, k);
                        self.a.ld(RDX, RSP, SPILL + 8);
                        self.a.alu_i(true, ADD, RDX, 1 << size);
                        self.ldx(R9, rt2);
                        self.store(size, pc, k);
                    }
                    self.writeback(rn, idx);
                }
                Op::MulAdd { sf, sub, rd, rn, rm, ra } => {
                    self.ldx(RAX, rn);
                    self.ldx(RCX, rm);
                    self.a.imul(sf, RAX, RCX);
                    self.ldx(RDX, ra);
                    if sub {
                        self.a.alu(sf, SUB, RDX, RAX);
                        self.stx(RDX, rd, sf);
                    } else {
                        self.a.alu(sf, ADD, RAX, RDX);
                        self.stx(RAX, rd, sf);
                    }
                }
                Op::ShiftV { sf, shift, rd, rn, rm } => {
                    self.ldx(RAX, rn);
                    self.ldx(RCX, rm);
                    let digit = match shift {
                        Shift::Lsl => 4,
                        Shift::Lsr => 5,
                        Shift::Asr => 7,
                        Shift::Ror => 1,
                    };
                    // x86 masks the count to the operand size, as ARM does.
                    self.a.shift_cl(sf, digit, RAX);
                    self.stx(RAX, rd, sf);
                }
                Op::CondSel { sf, inv, inc, cond, rd, rn, rm } => {
                    self.cond(cond);
                    self.a.mov(false, R10, RAX);
                    self.ldx(RCX, rm);
                    if inv {
                        self.a.not(true, RCX);
                    }
                    if inc {
                        self.a.alu_i(true, ADD, RCX, 1);
                    }
                    self.ldx(RDX, rn);
                    self.a.test(false, R10, R10);
                    self.a.cmov(CC_E, RDX, RCX);
                    self.stx(RDX, rd, sf);
                }
                Op::CondCmp { sf, sub, imm, rn, rm, nzcv, cond } => {
                    self.cond(cond);
                    self.a.test(false, RAX, RAX);
                    let skip = self.a.jcc(CC_E);
                    self.ldx(RAX, rn);
                    if imm {
                        self.a.alu_i(sf, if sub { SUB } else { ADD }, RAX, rm as i32);
                    } else {
                        self.ldx(RCX, rm);
                        self.a.alu(sf, if sub { SUB } else { ADD }, RAX, RCX);
                    }
                    self.flags_arith(sub);
                    let done = self.a.jmp();
                    self.a.here(skip);
                    for (bit, at) in [(8, self.o.n), (4, self.o.z), (2, self.o.c), (1, self.o.v)] {
                        self.a.store_byte(at, (nzcv & bit != 0) as u8);
                    }
                    self.a.here(done);
                }
                Op::Clz { sf, rd, rn } if self.lzcnt => {
                    self.ldx(RAX, rn);
                    self.a.lzcnt(sf, RAX, RAX);
                    self.stx(RAX, rd, true);
                }
                Op::Rev { sf, bytes, rd, rn } if bytes == 3 || (!sf && bytes == 2) => {
                    self.ldx(RAX, rn);
                    self.a.bswap(sf, RAX);
                    self.stx(RAX, rd, sf);
                }
                Op::Mrs { rt, reg } if reg == crate::decode::sysreg::TPIDR_EL0 => {
                    self.a.ld(RAX, RBX, self.o.tpidr);
                    self.stx(RAX, rt, true);
                }
                Op::Msr { rt, reg } if reg == crate::decode::sysreg::TPIDR_EL0 => {
                    self.ldx(RAX, rt);
                    self.a.st(RAX, RBX, self.o.tpidr);
                }
                Op::Svc { .. } | Op::Brk { .. } | Op::Hlt { .. } | Op::Undefined { .. } => {
                    // These stop the machine (or fault): interpreted, and last.
                    self.fallback(pc, k);
                    self.set_pc(next);
                    self.end(n);
                    return true;
                }
                _ => self.fallback(pc, k),
            }
            false
        }
    }

    fn logic(op: LogicOp) -> (u8, u8) {
        match op {
            LogicOp::And | LogicOp::Ands => AND,
            LogicOp::Orr => OR,
            LogicOp::Eor => XOR,
        }
    }

    /// Translate the block starting at `pc`; its address, or None when no
    /// block can start there.
    pub fn compile(m: &mut Machine, pc: u64) -> Option<(usize, u8)> {
        let t0 = stats::on().then(std::time::Instant::now);
        let r = compile_block(m, pc);
        if let Some(t0) = t0 {
            stats::add(&stats::COMPILE_NS, t0.elapsed().as_nanos() as u64);
        }
        r
    }

    fn compile_block(m: &mut Machine, pc: u64) -> Option<(usize, u8)> {
        let mut t = Tr {
            a: Asm { b: Vec::with_capacity(16 << 10) },
            o: off(),
            exits: Vec::with_capacity(MAX_BLOCK),
            ends: Vec::with_capacity(4),
            cold: Vec::with_capacity(MAX_BLOCK), lzcnt: std::arch::is_x86_feature_detected!("lzcnt"), start: pc };
        // push rbx; push r12; sub rsp, FRAME; mov rbx, rcx; mov r12, rdx
        t.a.byte(0x53);
        t.a.b.extend([0x41, 0x54]);
        t.a.rr(true, &[0x81], 5, RSP, false);
        t.a.d32(FRAME);
        t.a.mov(true, RBX, RCX);
        t.a.mov(true, R12, RDX);
        let mut at = pc;
        let mut k = 0u32;
        loop {
            let op = m.fetch_op(at).ok()?;
            let ended = t.op(op, at, k);
            k += 1;
            at = at.wrapping_add(4);
            if ended {
                break;
            }
            if k as usize >= MAX_BLOCK || at & 0xfff == 0 {
                t.set_pc(at);
                t.end(k);
                break;
            }
        }
        // Normal ends: retire, return 0. Stops: retire the ones before, return 1.
        let retire = |t: &mut Tr, jumps: Vec<(usize, u32)>, ret: u32| {
            let mut by: Vec<(u32, Vec<usize>)> = Vec::new();
            for (j, n) in jumps {
                match by.iter_mut().find(|e| e.0 == n) {
                    Some(e) => e.1.push(j),
                    None => by.push((n, vec![j])),
                }
            }
            for (n, js) in by {
                for j in js {
                    t.a.here(j);
                }
                if n > 0 {
                    t.a.rm(true, &[0x81], 0, RBX, t.o.retired);
                    t.a.d32(n as i32);
                }
                t.a.imm(RAX, ret as u64);
                // add rsp, FRAME; pop r12; pop rbx; ret
                t.a.rr(true, &[0x81], 0, RSP, false);
                t.a.d32(FRAME);
                t.a.b.extend([0x41, 0x5c]);
                t.a.byte(0x5b);
                t.a.byte(0xc3);
            }
        };
        let ends = std::mem::take(&mut t.ends);
        retire(&mut t, ends, 0);
        t.emit_cold();
        let exits = std::mem::take(&mut t.exits);
        retire(&mut t, exits, 1);
        if stats::on() {
            stats::add(&stats::COMPILED, 1);
            stats::add(&stats::CODE_BYTES, t.a.b.len() as u64);
        }
        install(&t.a.b).map(|c| (c, k as u8))
    }
}

/// Differential tests: random instruction blocks run translated and
/// interpreted must leave identical machines.
#[cfg(all(test, windows, target_arch = "x86_64"))]
mod tests {
    use crate::decode::{decode, Op};
    use crate::machine::{Exit, Fault, Machine};
    use crate::memory::Memory;

    const CODE: u64 = 0x10000;
    /// Where the same code also sits: blocks translated at CODE run here.
    const CODE2: u64 = 0x18000;
    const DATA: u64 = 0x20000;
    const DATA_LEN: u64 = 0x30000;
    const MID: u64 = DATA + DATA_LEN / 2;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    /// Instructions worth fuzzing (the rest are interpreted either way).
    fn wanted(op: &Op) -> bool {
        !matches!(op, Op::Undecoded | Op::Undefined { .. } | Op::Svc { .. } | Op::Brk { .. } | Op::Hlt { .. } | Op::Simd(_) | Op::Mrs { .. } | Op::Msr { .. })
    }

    fn machine(rng: &mut Rng, code: &[u32], jit: bool) -> Machine {
        let mut m = Machine::new(Memory::new(CODE, (DATA + DATA_LEN - CODE) as usize));
        m.jit = jit;
        let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
        m.load(CODE, &bytes).unwrap();
        m.load(CODE2, &bytes).unwrap();
        let mut fill = Rng(rng.0);
        let data: Vec<u8> = (0..DATA_LEN).map(|_| fill.next() as u8).collect();
        m.load(DATA, &data).unwrap();
        for x in &mut m.cpu.x {
            // Half the registers point into the data, the rest are random
            // (with some small and edge values for the flag cases).
            *x = match rng.next() % 6 {
                0..=2 => MID + (rng.next() % 512) * 8 - 2048,
                3 => rng.next() % 64,
                4 => [0, 1, u64::MAX, 1 << 63, (1 << 63) - 1, 0x8000_0000, 0x7fff_ffff, 0xffff_ffff][rng.next() as usize % 8],
                _ => rng.next(),
            };
        }
        let f = rng.next();
        [m.cpu.n, m.cpu.z, m.cpu.c, m.cpu.v] = [f & 1 != 0, f & 2 != 0, f & 4 != 0, f & 8 != 0];
        m.cpu.pc = CODE;
        m
    }

    fn state(m: &Machine, r: &Result<Option<Exit>, Fault>) -> String {
        let c = &m.cpu;
        let mut s = format!("{r:?} pc {:#x} nzcv {}{}{}{} retired {}\n", c.pc, c.n as u8, c.z as u8, c.c as u8, c.v as u8, m.retired);
        for (i, x) in c.x.iter().enumerate() {
            s += &format!("x{i}={x:#x} ");
        }
        let data = m.mem.read_bytes(DATA, DATA_LEN as usize).unwrap();
        s += &format!("\nmemory hash {:#x}", data.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3)));
        s
    }

    #[test]
    fn translated_blocks_match_the_interpreter() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut checked = 0;
        for case in 0..20000 {
            // A block of 1..8 instructions the decoder knows.
            let n = 1 + rng.next() as usize % 8;
            let mut code = Vec::new();
            while code.len() < n {
                let w = rng.next() as u32;
                if wanted(&decode(w)) {
                    code.push(w);
                }
            }
            code.push(0xd400_0001); // svc #0: stop here when the block falls through
            let seed = rng.next();
            // Translate at CODE, then run both copies from CODE2.
            let mut a = machine(&mut Rng(seed), &code, false);
            let mut b = machine(&mut Rng(seed), &code, true);
            let Some((block, len)) = super::compile(&mut b, CODE) else { continue };
            a.cpu.pc = CODE2;
            b.cpu.pc = CODE2;
            // The interpreter runs exactly the instructions the block holds.
            let mut ra = Ok(None);
            for _ in 0..len {
                ra = a.step();
                if !matches!(ra, Ok(None)) || a.cpu.pc != CODE2 + 4 * a.retired {
                    break;
                }
            }
            if let Ok(None) = ra {
                // The block ended in a branch or ran out: no stop.
            }
            let f: super::BlockFn = unsafe { std::mem::transmute(block) };
            let stop = unsafe { f(&mut b, CODE2) };
            let rb = if stop != 0 { b.jit_exit.take().unwrap().map(Some) } else { Ok(None) };
            let (sa, sb) = (state(&a, &ra), state(&b, &rb));
            if sa != sb {
                let ops: Vec<String> = code.iter().map(|w| format!("{w:#010x} {:?}", decode(*w))).collect();
                panic!("case {case}: block differs\n{}\ninterpreted: {sa}\ntranslated:  {sb}", ops.join("\n"));
            }
            checked += 1;
        }
        assert!(checked > 10000, "only {checked} blocks compiled");
    }
}
