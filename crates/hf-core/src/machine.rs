//! CPU state and the interpreter loop (decoded instructions are cached per page, see [`crate::memory`]).

use crate::bits::wr;
use crate::decode::{decode, sysreg, AtomicOp, BfmKind, Extend, Index, LdKind, LogicOp, MovKind, Op, Shift};
use crate::memory::Memory;

/// The instruction set a machine runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Arch {
    #[default]
    Arm64,
    /// x86-64, on the hypervisor (see [`crate::hv`] for the register layout).
    X64,
}

/// Architectural state of one AArch64 core (EL0 view), or of an x86-64
/// core as [`crate::hv`] lays it out.
#[derive(Clone, Debug, Default)]
pub struct Cpu {
    /// Which layout this is.
    pub arch: Arch,
    /// X0..X30, with index 31 holding SP.
    pub x: [u64; 32],
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v: bool,
    /// Thread pointer (bionic/musl/glibc TLS base).
    pub tpidr_el0: u64,
    pub fpcr: u64,
    pub fpsr: u64,
    /// Exclusive monitor: address reserved by the last load-exclusive.
    pub excl: Option<u64>,
    /// SIMD&FP registers V0..V31 (Q/D/S/H/B views are the low bits).
    pub vr: [u128; 32],
    /// x86-64: `vr` and `fpcr` are stale, the true values are still in the
    /// hypervisor's processor (reading them on every exit is costly).
    /// [`Machine::sync_fp`] fetches them.
    pub fp_in_vm: bool,
    /// ... and in which of its processors.
    pub vcpu: u8,
    /// x86-64: not 0 when `vr` and `fpcr` are stale and the true values
    /// were set aside by the hypervisor layer under this number (see
    /// [`crate::hv`]).
    pub fp_parked: u64,
}

impl Cpu {
    /// Length of the system call instruction (`svc` or `syscall`), to
    /// step back over it when a call restarts.
    pub fn syscall_len(&self) -> u64 {
        if self.arch == Arch::X64 {
            2
        } else {
            4
        }
    }

    fn sp_index(&self) -> usize {
        if self.arch == Arch::X64 {
            crate::hv::RSP
        } else {
            31
        }
    }
    pub fn sp(&self) -> u64 {
        self.x[self.sp_index()]
    }
    pub fn set_sp(&mut self, v: u64) {
        let i = self.sp_index();
        self.x[i] = v;
    }
}

/// Why [`Machine::run`] returned control to the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// `SVC #imm`; PC already points at the next instruction.
    Svc(u16),
    Brk(u16),
    Hlt(u16),
    /// The instruction budget ran out.
    Limit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Unmapped { addr: u64, pc: u64 },
    MisalignedPc { pc: u64 },
    Undefined { pc: u64, insn: u32 },
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Fault::Unmapped { addr, pc } => write!(f, "unmapped access to {addr:#x} at pc {pc:#x}"),
            Fault::MisalignedPc { pc } => write!(f, "misaligned pc {pc:#x}"),
            Fault::Undefined { pc, insn } => write!(f, "undefined instruction {insn:#010x} at pc {pc:#x}"),
        }
    }
}

impl std::error::Error for Fault {}

#[inline(always)]
fn add_with_carry(sf: bool, x: u64, y: u64, cin: bool) -> (u64, [bool; 4]) {
    if sf {
        let (r1, c1) = x.overflowing_add(y);
        let (r, c2) = r1.overflowing_add(cin as u64);
        let v = ((x ^ r) & (y ^ r)) >> 63 != 0;
        (r, [r >> 63 != 0, r == 0, c1 | c2, v])
    } else {
        let (x, y) = (x as u32, y as u32);
        let (r1, c1) = x.overflowing_add(y);
        let (r, c2) = r1.overflowing_add(cin as u32);
        let v = ((x ^ r) & (y ^ r)) >> 31 != 0;
        (r as u64, [r >> 31 != 0, r == 0, c1 | c2, v])
    }
}

#[inline(always)]
fn shift(sf: bool, v: u64, sh: Shift, amt: u32) -> u64 {
    if sf {
        match sh {
            Shift::Lsl => v << amt,
            Shift::Lsr => v >> amt,
            Shift::Asr => ((v as i64) >> amt) as u64,
            Shift::Ror => v.rotate_right(amt),
        }
    } else {
        let v = v as u32;
        (match sh {
            Shift::Lsl => v << amt,
            Shift::Lsr => v >> amt,
            Shift::Asr => ((v as i32) >> amt) as u32,
            Shift::Ror => v.rotate_right(amt),
        }) as u64
    }
}

#[inline(always)]
pub(crate) fn extend(v: u64, ext: Extend, amt: u8) -> u64 {
    let e = match ext {
        Extend::Uxtb => v as u8 as u64,
        Extend::Uxth => v as u16 as u64,
        Extend::Uxtw => v as u32 as u64,
        Extend::Uxtx | Extend::Sxtx => v,
        Extend::Sxtb => v as i8 as i64 as u64,
        Extend::Sxth => v as i16 as i64 as u64,
        Extend::Sxtw => v as i32 as i64 as u64,
    };
    e << amt
}

#[inline(always)]
fn size_mask(v: u64, size: u8) -> u64 {
    if size >= 3 {
        v
    } else {
        v & ((1u64 << (8 << size)) - 1)
    }
}

#[inline(always)]
fn sign_extend_load(v: u64, size: u8) -> u64 {
    match size {
        0 => v as i8 as i64 as u64,
        1 => v as i16 as i64 as u64,
        2 => v as i32 as i64 as u64,
        _ => v,
    }
}

pub struct Machine {
    pub cpu: Cpu,
    pub mem: Memory,
    /// Instructions retired since creation.
    pub retired: u64,
    /// Run hot code translated to host code ([`crate::jit`]).
    pub jit: bool,
    /// Why translated code stopped the machine.
    pub(crate) jit_exit: Option<Result<Exit, Fault>>,
    /// Set (to 1) by the helpers translated code calls, when it must stop.
    pub(crate) jit_flag: u8,
}

impl Machine {
    /// Make `cpu.vr` and `cpu.fpcr` current (x86-64 leaves them in the
    /// hypervisor until needed): before the registers are copied, saved
    /// in a signal frame, or replaced by another thread's.
    pub fn sync_fp(&mut self) {
        if self.cpu.fp_in_vm || self.cpu.fp_parked != 0 {
            crate::hv::sync_fp(&mut self.cpu);
        }
    }

    /// Before `cpu` is replaced by another thread's: as [`Self::sync_fp`],
    /// but the values may stay set aside until the thread runs again.
    pub fn park_fp(&mut self) {
        if self.cpu.fp_in_vm {
            crate::hv::park_fp(&mut self.cpu);
        }
    }

    pub fn new(mem: Memory) -> Self {
        Self { cpu: Cpu::default(), mem, retired: 0, jit: crate::jit::enabled(), jit_exit: None, jit_flag: 0 }
    }

    /// The decoded instruction at `pc` (for translated code's fallbacks).
    pub(crate) fn fetch_op(&mut self, pc: u64) -> Result<Op, Fault> {
        self.fetch(pc)
    }

    /// Execute one decoded instruction (for translated code's fallbacks).
    pub(crate) fn exec_op(&mut self, op: Op, pc: u64) -> Result<Option<Exit>, Fault> {
        self.exec(op, pc)
    }

    /// The process is being switched in: drop cached translations (another
    /// process may have run code from a page shared with this one).
    pub fn switched_in(&mut self) {
        self.mem.flush();
    }

    /// A copy for `fork`: same registers, memory shared copy-on-write.
    pub fn fork(&self) -> Self {
        let mut m = Machine::new(self.mem.fork());
        m.cpu = self.cpu.clone();
        m
    }

    /// Copy bytes into guest memory whatever its permissions (the loader's
    /// view); the range must be mapped.
    pub fn load(&mut self, addr: u64, bytes: &[u8]) -> Result<(), u64> {
        self.mem.load_bytes(addr, bytes)
    }

    // ---- register helpers: r31 is XZR for `x`, SP for `xsp` ----
    #[inline(always)]
    pub(crate) fn x(&self, r: u8) -> u64 {
        if r == 31 {
            0
        } else {
            self.cpu.x[r as usize]
        }
    }
    #[inline(always)]
    pub(crate) fn xsp(&self, r: u8) -> u64 {
        self.cpu.x[r as usize]
    }
    #[inline(always)]
    pub(crate) fn set_x(&mut self, r: u8, v: u64) {
        if r != 31 {
            self.cpu.x[r as usize] = v;
        }
    }
    #[inline(always)]
    pub(crate) fn set_xsp(&mut self, r: u8, v: u64) {
        self.cpu.x[r as usize] = v;
    }
    #[inline(always)]
    pub(crate) fn set_flags(&mut self, f: [bool; 4]) {
        [self.cpu.n, self.cpu.z, self.cpu.c, self.cpu.v] = f;
    }
    #[inline(always)]
    pub(crate) fn set_nzcv(&mut self, nzcv: u8) {
        self.set_flags([nzcv & 8 != 0, nzcv & 4 != 0, nzcv & 2 != 0, nzcv & 1 != 0]);
    }

    #[inline(always)]
    pub(crate) fn cond(&self, cond: u8) -> bool {
        let c = &self.cpu;
        let r = match cond >> 1 {
            0 => c.z,
            1 => c.c,
            2 => c.n,
            3 => c.v,
            4 => c.c && !c.z,
            5 => c.n == c.v,
            6 => c.n == c.v && !c.z,
            _ => true,
        };
        if cond & 1 == 1 && cond != 15 {
            !r
        } else {
            r
        }
    }

    #[inline(always)]
    pub(crate) fn ld(&self, pc: u64, addr: u64, size: u8) -> Result<u64, Fault> {
        self.mem.read(addr, size).map_err(|addr| Fault::Unmapped { addr, pc })
    }

    #[inline(always)]
    pub(crate) fn st(&mut self, pc: u64, addr: u64, size: u8, v: u64) -> Result<(), Fault> {
        self.mem.write(addr, size, v).map_err(|addr| Fault::Unmapped { addr, pc })
    }

    #[inline(always)]
    fn load_kind(&mut self, pc: u64, addr: u64, size: u8, kind: LdKind, rt: u8) -> Result<(), Fault> {
        match kind {
            LdKind::Store => self.st(pc, addr, size, self.x(rt)),
            LdKind::Zext => {
                let v = self.ld(pc, addr, size)?;
                self.set_x(rt, v);
                Ok(())
            }
            LdKind::Sext64 => {
                let v = self.ld(pc, addr, size)?;
                self.set_x(rt, sign_extend_load(v, size));
                Ok(())
            }
            LdKind::Sext32 => {
                let v = self.ld(pc, addr, size)?;
                self.set_x(rt, sign_extend_load(v, size) as u32 as u64);
                Ok(())
            }
        }
    }

    #[inline(always)]
    fn fetch(&mut self, pc: u64) -> Result<Op, Fault> {
        if pc & 3 != 0 {
            return Err(Fault::MisalignedPc { pc });
        }
        let (slot, insn) = self.mem.fetch(pc).map_err(|addr| Fault::Unmapped { addr, pc })?;
        // SAFETY: the slot lives in the page's decode table, which stays
        // allocated while the page is mapped; nothing runs in between.
        let op = unsafe { *slot };
        if !matches!(op, Op::Undecoded) {
            return Ok(op);
        }
        let op = decode(insn);
        unsafe { *slot = op };
        Ok(op)
    }

    /// Execute one instruction.
    pub fn step(&mut self) -> Result<Option<Exit>, Fault> {
        let pc = self.cpu.pc;
        let op = self.fetch(pc)?;
        let r = self.exec(op, pc);
        if r.is_ok() {
            self.retired += 1;
        }
        r
    }

    /// Run until an exit event, a fault, or `budget` instructions have retired.
    pub fn run(&mut self, budget: u64) -> Result<Exit, Fault> {
        if self.cpu.arch == Arch::X64 {
            return crate::hv::run(self, budget);
        }
        if self.jit {
            return self.run_jit(budget);
        }
        for _ in 0..budget {
            let pc = self.cpu.pc;
            let op = self.fetch(pc)?;
            let r = self.exec(op, pc)?;
            self.retired += 1;
            if let Some(exit) = r {
                return Ok(exit);
            }
        }
        Ok(Exit::Limit)
    }

    /// [`Machine::run`] with translation: hot blocks run as host code,
    /// the rest is interpreted. The budget is kept to within one block.
    fn run_jit(&mut self, budget: u64) -> Result<Exit, Fault> {
        let end = self.retired.saturating_add(budget);
        while self.retired < end {
            let pc = self.cpu.pc;
            if pc & 3 != 0 {
                return Err(Fault::MisalignedPc { pc });
            }
            let (slot, insn, jp) = self.mem.fetch_jit(pc).map_err(|addr| Fault::Unmapped { addr, pc })?;
            let i = (pc as usize & 0xfff) / 4;
            // SAFETY: the table belongs to the page holding `pc`, which
            // stays mapped while this runs (nothing unmaps in between).
            let jp = unsafe { &mut *jp };
            // A block runs whole; when fewer instructions are left in the
            // budget it is interpreted instead, so the machine stops on
            // exactly the same instruction as without translation.
            #[cfg(all(windows, target_arch = "x86_64"))]
            if let Some((code, len)) = jp.block(i).filter(|b| b.1 <= end - self.retired) {
                // SAFETY: code made by `jit::compile` for this machine type.
                let f: crate::jit::BlockFn = unsafe { std::mem::transmute(code) };
                if crate::jit::stats::on() {
                    crate::jit::stats::add(&crate::jit::stats::BLOCKS, 1);
                    crate::jit::stats::add(&crate::jit::stats::IN_BLOCKS, len);
                }
                if unsafe { f(self, pc) } != 0 {
                    self.jit_flag = 0;
                    return self.jit_exit.take().expect("translated code stopped without a reason");
                }
                continue;
            }
            if jp.warm(i) {
                let code = crate::jit::compile(self, pc);
                // The page is still mapped: compiling only reads it.
                let (_, _, jp) = self.mem.fetch_jit(pc).map_err(|addr| Fault::Unmapped { addr, pc })?;
                unsafe { (*jp).set(i, code) };
                if code.is_some_and(|c| c.1 as u64 <= end - self.retired) {
                    continue;
                }
            }
            // SAFETY: as in `fetch`.
            let mut op = unsafe { *slot };
            if matches!(op, Op::Undecoded) {
                op = decode(insn);
                unsafe { *slot = op };
            }
            if crate::jit::stats::on() {
                crate::jit::stats::add(&crate::jit::stats::COLD, 1);
            }
            let r = self.exec(op, pc)?;
            self.retired += 1;
            if let Some(exit) = r {
                return Ok(exit);
            }
        }
        Ok(Exit::Limit)
    }

    #[inline(always)]
    fn exec(&mut self, op: Op, pc: u64) -> Result<Option<Exit>, Fault> {
        let mut next = pc.wrapping_add(4);
        match op {
            Op::Undecoded => unreachable!("fetch never returns Undecoded"),
            Op::Nop => {}
            Op::Undefined { insn } => return Err(Fault::Undefined { pc, insn }),

            Op::MovWide { sf, kind, rd, imm16, hw } => {
                let sh = 16 * hw as u32;
                let imm = (imm16 as u64) << sh;
                let v = match kind {
                    MovKind::Z => imm,
                    MovKind::N => !imm,
                    MovKind::K => (self.x(rd) & !(0xffffu64 << sh)) | imm,
                };
                self.set_x(rd, wr(sf, v));
            }
            Op::Adr { rd, page, imm } => {
                let base = if page { pc & !0xfff } else { pc };
                self.set_x(rd, base.wrapping_add(imm as u64));
            }
            Op::AddSubImm { sf, sub, s, rd, rn, imm } => {
                let a = self.xsp(rn);
                let b = imm as u64;
                let (r, f) = if sub { add_with_carry(sf, a, !b, true) } else { add_with_carry(sf, a, b, false) };
                if s {
                    self.set_flags(f);
                    self.set_x(rd, r);
                } else {
                    self.set_xsp(rd, r);
                }
            }
            Op::AddSubShift { sf, sub, s, rd, rn, rm, shift: sh, amt } => {
                let a = self.x(rn);
                let b = shift(sf, self.x(rm), sh, amt as u32);
                let (r, f) = if sub { add_with_carry(sf, a, !b, true) } else { add_with_carry(sf, a, b, false) };
                if s {
                    self.set_flags(f);
                }
                self.set_x(rd, r);
            }
            Op::AddSubExt { sf, sub, s, rd, rn, rm, ext, amt } => {
                let a = self.xsp(rn);
                let b = extend(self.x(rm), ext, amt);
                let (r, f) = if sub { add_with_carry(sf, a, !b, true) } else { add_with_carry(sf, a, b, false) };
                if s {
                    self.set_flags(f);
                    self.set_x(rd, r);
                } else {
                    self.set_xsp(rd, r);
                }
            }
            Op::AddSubCarry { sf, sub, s, rd, rn, rm } => {
                let (a, b) = (self.x(rn), self.x(rm));
                let (r, f) = add_with_carry(sf, a, if sub { !b } else { b }, self.cpu.c);
                if s {
                    self.set_flags(f);
                }
                self.set_x(rd, wr(sf, r));
            }
            Op::LogicImm { sf, op, rd, rn, imm } => {
                let a = self.x(rn);
                let r = wr(sf, logic(op, a, imm));
                if op == LogicOp::Ands {
                    self.set_flags(logic_flags(sf, r));
                    self.set_x(rd, r);
                } else {
                    self.set_xsp(rd, r);
                }
            }
            Op::LogicShift { sf, op, inv, rd, rn, rm, shift: sh, amt } => {
                let mut b = shift(sf, self.x(rm), sh, amt as u32);
                if inv {
                    b = !b;
                }
                let r = wr(sf, logic(op, self.x(rn), b));
                if op == LogicOp::Ands {
                    self.set_flags(logic_flags(sf, r));
                }
                self.set_x(rd, r);
            }
            Op::Bfm { sf, kind, rd, rn, immr, imms, wmask, tmask } => {
                let src = self.x(rn);
                let dst = if kind == BfmKind::Insert { self.x(rd) } else { 0 };
                let rot = shift(sf, src, Shift::Ror, immr as u32);
                let bot = (dst & !wmask) | (rot & wmask);
                let top = match kind {
                    BfmKind::Signed => {
                        if (src >> imms) & 1 == 1 {
                            u64::MAX
                        } else {
                            0
                        }
                    }
                    _ => dst,
                };
                self.set_x(rd, wr(sf, (top & !tmask) | (bot & tmask)));
            }
            Op::Extr { sf, rd, rn, rm, lsb } => {
                let (hi, lo) = (self.x(rn), self.x(rm));
                let r = if sf {
                    if lsb == 0 {
                        lo
                    } else {
                        (lo >> lsb) | (hi << (64 - lsb))
                    }
                } else {
                    ((((hi as u32 as u64) << 32) | lo as u32 as u64) >> lsb) as u32 as u64
                };
                self.set_x(rd, r);
            }

            Op::B { link, off } => {
                if link {
                    self.cpu.x[30] = next;
                }
                next = pc.wrapping_add(off as u64);
            }
            Op::BCond { cond, off } => {
                if self.cond(cond) {
                    next = pc.wrapping_add(off as u64);
                }
            }
            Op::Cbz { sf, nz, rt, off } => {
                if (wr(sf, self.x(rt)) != 0) == nz {
                    next = pc.wrapping_add(off as u64);
                }
            }
            Op::Tbz { nz, rt, bit, off } => {
                if ((self.x(rt) >> bit) & 1 == 1) == nz {
                    next = pc.wrapping_add(off as u64);
                }
            }
            Op::BrReg { rn, link } => {
                let target = self.x(rn);
                if link {
                    self.cpu.x[30] = next;
                }
                next = target;
            }

            Op::Ldst { size, kind, rt, rn, off, idx } => {
                let base = self.xsp(rn);
                let upd = base.wrapping_add(off as u64);
                let addr = if idx == Index::Post { base } else { upd };
                self.load_kind(pc, addr, size, kind, rt)?;
                if idx != Index::Offset {
                    self.set_xsp(rn, upd);
                }
            }
            Op::LdstReg { size, kind, rt, rn, rm, ext, amt } => {
                let addr = self.xsp(rn).wrapping_add(extend(self.x(rm), ext, amt));
                self.load_kind(pc, addr, size, kind, rt)?;
            }
            Op::LdrLit { size, sext, rt, off } => {
                let v = self.ld(pc, pc.wrapping_add(off as u64), size)?;
                self.set_x(rt, if sext { sign_extend_load(v, size) } else { v });
            }
            Op::Ldp { size, load, sext, rt, rt2, rn, off, idx } => {
                let base = self.xsp(rn);
                let upd = base.wrapping_add(off as u64);
                let addr = if idx == Index::Post { base } else { upd };
                let addr2 = addr.wrapping_add(1 << size);
                if load {
                    let a = self.ld(pc, addr, size)?;
                    let b = self.ld(pc, addr2, size)?;
                    let fix = |v| if sext { sign_extend_load(v, size) } else { v };
                    self.set_x(rt, fix(a));
                    self.set_x(rt2, fix(b));
                } else {
                    let (a, b) = (self.x(rt), self.x(rt2));
                    self.st(pc, addr, size, a)?;
                    self.st(pc, addr2, size, b)?;
                }
                if idx != Index::Offset {
                    self.set_xsp(rn, upd);
                }
            }

            Op::MulAdd { sf, sub, rd, rn, rm, ra } => {
                let p = self.x(rn).wrapping_mul(self.x(rm));
                let a = self.x(ra);
                self.set_x(rd, wr(sf, if sub { a.wrapping_sub(p) } else { a.wrapping_add(p) }));
            }
            Op::MulAddL { signed, sub, rd, rn, rm, ra } => {
                let (n, m) = (self.x(rn), self.x(rm));
                let p = if signed {
                    (n as i32 as i64).wrapping_mul(m as i32 as i64) as u64
                } else {
                    (n as u32 as u64).wrapping_mul(m as u32 as u64)
                };
                let a = self.x(ra);
                self.set_x(rd, if sub { a.wrapping_sub(p) } else { a.wrapping_add(p) });
            }
            Op::MulHigh { signed, rd, rn, rm } => {
                let (n, m) = (self.x(rn), self.x(rm));
                let r = if signed {
                    ((n as i64 as i128 * m as i64 as i128) >> 64) as u64
                } else {
                    ((n as u128 * m as u128) >> 64) as u64
                };
                self.set_x(rd, r);
            }
            Op::Div { sf, signed, rd, rn, rm } => {
                let (n, m) = (self.x(rn), self.x(rm));
                let r = match (sf, signed) {
                    (_, _) if wr(sf, m) == 0 => 0,
                    (true, false) => n / m,
                    (true, true) => (n as i64).wrapping_div(m as i64) as u64,
                    (false, false) => ((n as u32) / (m as u32)) as u64,
                    (false, true) => (n as i32).wrapping_div(m as i32) as u32 as u64,
                };
                self.set_x(rd, r);
            }
            Op::Crc32 { castagnoli, size, rd, rn, rm } => {
                // Bit-reflected CRC over the low 2^size bytes of Rm, no inversions.
                let poly: u32 = if castagnoli { 0x82f6_3b78 } else { 0xedb8_8320 };
                let mut crc = self.x(rn) as u32;
                let data = self.x(rm);
                for k in 0..(1u32 << size) {
                    crc ^= (data >> (8 * k)) as u8 as u32;
                    for _ in 0..8 {
                        crc = (crc >> 1) ^ if crc & 1 != 0 { poly } else { 0 };
                    }
                }
                self.set_x(rd, crc as u64);
            }
            Op::ShiftV { sf, shift: sh, rd, rn, rm } => {
                let amt = (self.x(rm) % if sf { 64 } else { 32 }) as u32;
                self.set_x(rd, shift(sf, self.x(rn), sh, amt));
            }
            Op::CondSel { sf, inv, inc, cond, rd, rn, rm } => {
                let r = if self.cond(cond) {
                    self.x(rn)
                } else {
                    let mut v = self.x(rm);
                    if inv {
                        v = !v;
                    }
                    if inc {
                        v = v.wrapping_add(1);
                    }
                    v
                };
                self.set_x(rd, wr(sf, r));
            }
            Op::CondCmp { sf, sub, imm, rn, rm, nzcv, cond } => {
                if self.cond(cond) {
                    let a = self.x(rn);
                    let b = if imm { rm as u64 } else { self.x(rm) };
                    let (_, f) = if sub { add_with_carry(sf, a, !b, true) } else { add_with_carry(sf, a, b, false) };
                    self.set_flags(f);
                } else {
                    self.set_nzcv(nzcv);
                }
            }
            Op::Clz { sf, rd, rn } => {
                let v = self.x(rn);
                let r = if sf { v.leading_zeros() } else { (v as u32).leading_zeros() };
                self.set_x(rd, r as u64);
            }
            Op::Rbit { sf, rd, rn } => {
                let v = self.x(rn);
                self.set_x(rd, if sf { v.reverse_bits() } else { (v as u32).reverse_bits() as u64 });
            }
            Op::Rev { sf, bytes, rd, rn } => {
                let v = self.x(rn);
                let r = match bytes {
                    1 => ((v & 0x00ff_00ff_00ff_00ff) << 8) | ((v >> 8) & 0x00ff_00ff_00ff_00ff),
                    2 => (((v >> 32) as u32).swap_bytes() as u64) << 32 | (v as u32).swap_bytes() as u64,
                    _ => v.swap_bytes(),
                };
                self.set_x(rd, wr(sf, r));
            }

            Op::Excl { size, load, pair, rs, rt, rt2, rn } => {
                let addr = self.xsp(rn);
                let addr2 = addr.wrapping_add(1 << size);
                if load {
                    let a = self.ld(pc, addr, size)?;
                    let b = if pair { Some(self.ld(pc, addr2, size)?) } else { None };
                    self.set_x(rt, a);
                    if let Some(b) = b {
                        self.set_x(rt2, b);
                    }
                    self.cpu.excl = Some(addr);
                } else {
                    // Single core: the reservation only breaks if the address differs.
                    let ok = self.cpu.excl == Some(addr);
                    if ok {
                        let (a, b) = (self.x(rt), self.x(rt2));
                        self.st(pc, addr, size, a)?;
                        if pair {
                            self.st(pc, addr2, size, b)?;
                        }
                    }
                    self.cpu.excl = None;
                    self.set_x(rs, !ok as u64);
                }
            }
            Op::Cas { size, rs, rt, rn } => {
                let addr = self.xsp(rn);
                let old = self.ld(pc, addr, size)?;
                if old == size_mask(self.x(rs), size) {
                    let v = self.x(rt);
                    self.st(pc, addr, size, v)?;
                }
                self.set_x(rs, old);
            }
            Op::Atomic { size, op, rs, rt, rn } => {
                let addr = self.xsp(rn);
                let old = self.ld(pc, addr, size)?;
                let v = size_mask(self.x(rs), size);
                let (so, sv) = (sign_extend_load(old, size) as i64, sign_extend_load(v, size) as i64);
                let new = match op {
                    AtomicOp::Add => old.wrapping_add(v),
                    AtomicOp::Clr => old & !v,
                    AtomicOp::Eor => old ^ v,
                    AtomicOp::Set => old | v,
                    AtomicOp::Smax => if so >= sv { old } else { v },
                    AtomicOp::Smin => if so <= sv { old } else { v },
                    AtomicOp::Umax => old.max(v),
                    AtomicOp::Umin => old.min(v),
                    AtomicOp::Swp => v,
                };
                self.st(pc, addr, size, new)?;
                self.set_x(rt, old);
            }
            Op::Mrs { rt, reg } => {
                let c = &self.cpu;
                let v = match reg {
                    sysreg::TPIDR_EL0 => c.tpidr_el0,
                    sysreg::TPIDRRO_EL0 => 0,
                    sysreg::NZCV => {
                        (c.n as u64) << 31 | (c.z as u64) << 30 | (c.c as u64) << 29 | (c.v as u64) << 28
                    }
                    sysreg::FPCR => c.fpcr,
                    sysreg::FPSR => c.fpsr,
                    // Deterministic virtual counter: one tick per retired instruction at "1 GHz".
                    sysreg::CNTFRQ_EL0 => 1_000_000_000,
                    sysreg::CNTVCT_EL0 => self.retired,
                    // DZP=1: DC ZVA prohibited, so libc falls back to plain stores.
                    sysreg::DCZID_EL0 => 0x10,
                    // 64-byte I/D cache lines.
                    sysreg::CTR_EL0 => 0x8444_c004,
                    // Arm Ltd. "Cortex-A76"-like ID, as the Linux kernel would emulate it.
                    sysreg::MIDR_EL1 => 0x414f_d0b1,
                    _ => return Err(Fault::Undefined { pc, insn: 0xD530_0000 | (reg as u32) << 5 | rt as u32 }),
                };
                self.set_x(rt, v);
            }
            Op::Msr { rt, reg } => {
                let v = self.x(rt);
                match reg {
                    sysreg::TPIDR_EL0 => self.cpu.tpidr_el0 = v,
                    sysreg::NZCV => self.set_nzcv((v >> 28) as u8 & 15),
                    sysreg::FPCR => self.cpu.fpcr = v,
                    sysreg::FPSR => self.cpu.fpsr = v,
                    _ => return Err(Fault::Undefined { pc, insn: 0xD510_0000 | (reg as u32) << 5 | rt as u32 }),
                }
            }

            Op::Simd(s) => self.exec_simd(s, pc)?,

            Op::Svc { imm } => {
                self.cpu.pc = next;
                return Ok(Some(Exit::Svc(imm)));
            }
            Op::Brk { imm } => return Ok(Some(Exit::Brk(imm))),
            Op::Hlt { imm } => return Ok(Some(Exit::Hlt(imm))),
        }
        self.cpu.pc = next;
        Ok(None)
    }
}

#[inline(always)]
fn logic(op: LogicOp, a: u64, b: u64) -> u64 {
    match op {
        LogicOp::And | LogicOp::Ands => a & b,
        LogicOp::Orr => a | b,
        LogicOp::Eor => a ^ b,
    }
}

#[inline(always)]
fn logic_flags(sf: bool, r: u64) -> [bool; 4] {
    let n = if sf { r >> 63 } else { r >> 31 } & 1 == 1;
    [n, r == 0, false, false]
}
