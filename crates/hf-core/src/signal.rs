//! Linux/AArch64 signal frames.
//!
//! Delivering a signal to a handler pushes an `rt_sigframe` on the guest
//! stack, laid out exactly as the arm64 kernel does it, so libc code that
//! inspects it (`ucontext_t`, `siginfo_t`) works:
//!
//! ```text
//! sp ->  siginfo   (128 bytes)
//!        ucontext  (flags, link, stack_t, sigmask, pad, sigcontext:
//!                   fault_address, x0..x30, sp, pc, pstate,
//!                   __reserved[4096] = fpsimd_context + terminator)
//!        frame record {x29, x30}
//! ```
//!
//! The handler is entered with x0 = signal, x1 = &siginfo, x2 = &ucontext and
//! returns through `sa_restorer`, which calls `rt_sigreturn` with the same sp.

// Register save/restore loops index the CPU arrays and frame offsets together.
#![allow(clippy::needless_range_loop)]

use crate::machine::Machine;

pub const SIGILL: usize = 4;
pub const SIGTRAP: usize = 5;
pub const SIGBUS: usize = 7;
pub const SIGKILL: usize = 9;
pub const SIGSEGV: usize = 11;
pub const SIGPIPE: usize = 13;
pub const SIGALRM: usize = 14;
pub const SIGCHLD: usize = 17;
pub const SIGSTOP: usize = 19;

pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;

pub const SA_RESTORER: u64 = 0x0400_0000;
pub const SA_ONSTACK: u64 = 0x0800_0000;
pub const SA_RESTART: u64 = 0x1000_0000;
pub const SA_NODEFER: u64 = 0x4000_0000;
pub const SA_RESETHAND: u64 = 0x8000_0000;

pub const SS_ONSTACK: i32 = 1;
pub const SS_DISABLE: i32 = 2;

/// Signals that can never be caught, blocked or ignored.
pub const UNBLOCKABLE: u64 = bit(SIGKILL) | bit(SIGSTOP);

pub const fn bit(sig: usize) -> u64 {
    1 << (sig - 1)
}

/// What the default action does: terminate, or nothing. Stop signals are
/// treated as nothing (there is no job control).
pub fn default_terminates(sig: usize) -> bool {
    !matches!(sig, 17 | 18 | 19 | 20 | 21 | 22 | 23 | 28) // CHLD CONT STOP TSTP TTIN TTOU URG WINCH
}

/// One `struct sigaction` (kernel layout on arm64).
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct SigAct {
    pub handler: u64,
    pub flags: u64,
    pub restorer: u64,
    pub mask: u64,
}

impl SigAct {
    /// A handler function is installed (not SIG_DFL / SIG_IGN).
    pub fn caught(&self) -> bool {
        self.handler > SIG_IGN
    }

    pub fn from_bytes(b: &[u8]) -> Self {
        let w = |i: usize| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap());
        Self { handler: w(0), flags: w(1), restorer: w(2), mask: w(3) }
    }

    pub fn to_bytes(self) -> [u8; 32] {
        let mut b = [0; 32];
        for (i, v) in [self.handler, self.flags, self.restorer, self.mask].into_iter().enumerate() {
            b[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
        }
        b
    }
}

/// `stack_t`, as set by `sigaltstack`.
#[derive(Clone, Copy, Default)]
pub struct AltStack {
    pub sp: u64,
    pub flags: i32,
    pub size: u64,
}

impl AltStack {
    pub fn contains(&self, sp: u64) -> bool {
        self.size > 0 && sp > self.sp && sp <= self.sp + self.size
    }

    pub fn to_bytes(self) -> [u8; 24] {
        let mut b = [0; 24];
        b[0..8].copy_from_slice(&self.sp.to_le_bytes());
        b[8..12].copy_from_slice(&self.flags.to_le_bytes());
        b[16..24].copy_from_slice(&self.size.to_le_bytes());
        b
    }
}

/// Where a signal came from (`siginfo_t`).
#[derive(Clone, Copy, Debug)]
pub enum Origin {
    /// `kill`/`tgkill` from a process (si_code SI_USER / SI_TKILL).
    User { pid: u64, tkill: bool },
    /// A memory or instruction fault at this address.
    Fault { addr: u64, code: i32 },
    /// Raised by the kernel itself (e.g. SIGPIPE): SI_KERNEL.
    Kernel,
}

const INFO: usize = 128;
const UC: usize = INFO;
const MCTX: usize = UC + 176;
const REGS: usize = MCTX + 8;
const SP: usize = MCTX + 256;
const PC: usize = MCTX + 264;
const PSTATE: usize = MCTX + 272;
const RESERVED: usize = MCTX + 288;
const FPSIMD_MAGIC: u32 = 0x4650_8001;
const FPSIMD_SIZE: usize = 528;
/// sizeof(struct rt_sigframe) on arm64.
pub const FRAME: usize = RESERVED + 4096;

fn put(b: &mut [u8], at: usize, v: &[u8]) {
    b[at..at + v.len()].copy_from_slice(v);
}

/// Push a signal frame below `top` and point the CPU at `act.handler`.
/// `mask` is the signal mask to restore on return. Fails with the faulting
/// address if the stack is not writable.
/// `siginfo_t` (128 bytes, the same on arm64 and x86-64) at `b[at..]`.
fn put_siginfo(b: &mut [u8], at: usize, sig: usize, origin: Origin) {
    put(b, at, &(sig as i32).to_le_bytes());
    let (code, field) = match origin {
        Origin::User { pid, tkill } => (if tkill { -6 } else { 0 }, pid),
        Origin::Fault { addr, code } => (code, addr),
        Origin::Kernel => (0x80, 0),
    };
    put(b, at + 8, &code.to_le_bytes());
    match origin {
        Origin::User { .. } => put(b, at + 16, &(field as u32).to_le_bytes()), // si_pid (si_uid = 0)
        _ => put(b, at + 16, &field.to_le_bytes()),                         // si_addr
    }
}

pub fn push_frame(m: &mut Machine, top: u64, sig: usize, origin: Origin, act: &SigAct, mask: u64, alt: AltStack) -> Result<(), u64> {
    if m.cpu.arch == crate::machine::Arch::X64 {
        m.sync_fp();
        return x64::push_frame(m, top, sig, origin, act, mask, alt);
    }
    let frame = (top - FRAME as u64 - 16) & !15;
    let mut b = vec![0u8; FRAME + 16];
    let cpu = &m.cpu;

    put_siginfo(&mut b, 0, sig, origin);

    // ucontext: uc_flags, uc_link = 0; uc_stack; uc_sigmask
    let st = AltStack { flags: if alt.size == 0 { SS_DISABLE } else if alt.contains(cpu.sp()) { SS_ONSTACK } else { 0 }, ..alt };
    put(&mut b, UC + 16, &st.to_bytes());
    put(&mut b, UC + 40, &mask.to_le_bytes());

    // sigcontext
    if let Origin::Fault { addr, .. } = origin {
        put(&mut b, MCTX, &addr.to_le_bytes());
    }
    for i in 0..31 {
        put(&mut b, REGS + i * 8, &cpu.x[i].to_le_bytes());
    }
    put(&mut b, SP, &cpu.sp().to_le_bytes());
    put(&mut b, PC, &cpu.pc.to_le_bytes());
    put(&mut b, PSTATE, &pstate(cpu).to_le_bytes());
    put(&mut b, RESERVED, &FPSIMD_MAGIC.to_le_bytes());
    put(&mut b, RESERVED + 4, &(FPSIMD_SIZE as u32).to_le_bytes());
    put(&mut b, RESERVED + 8, &(cpu.fpsr as u32).to_le_bytes());
    put(&mut b, RESERVED + 12, &(cpu.fpcr as u32).to_le_bytes());
    for i in 0..32 {
        put(&mut b, RESERVED + 16 + i * 16, &cpu.vr[i].to_le_bytes());
    }
    // (a zero header after the fpsimd record terminates the list)

    // frame record, so unwinders can walk through the signal frame
    put(&mut b, FRAME, &cpu.x[29].to_le_bytes());
    put(&mut b, FRAME + 8, &cpu.x[30].to_le_bytes());

    m.load(frame, &b)?;
    let cpu = &mut m.cpu;
    cpu.x[0] = sig as u64;
    cpu.x[1] = frame;
    cpu.x[2] = frame + UC as u64;
    cpu.x[29] = frame + FRAME as u64;
    cpu.x[30] = if act.flags & SA_RESTORER != 0 { act.restorer } else { 0 };
    cpu.set_sp(frame);
    cpu.pc = act.handler;
    cpu.excl = None;
    Ok(())
}

/// The condition flags as `pstate` holds them (arm64).
pub fn pstate(cpu: &crate::machine::Cpu) -> u64 {
    (cpu.n as u64) << 31 | (cpu.z as u64) << 30 | (cpu.c as u64) << 29 | (cpu.v as u64) << 28
}

/// `rt_sigreturn`: restore the registers saved in the frame at sp. Returns
/// the signal mask to reinstate.
pub fn pop_frame(m: &mut Machine) -> Result<u64, u64> {
    if m.cpu.arch == crate::machine::Arch::X64 {
        m.sync_fp();
        return x64::pop_frame(m);
    }
    let frame = m.cpu.sp();
    let b = m.mem.read_bytes(frame, FRAME)?;
    let w = |at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
    let cpu = &mut m.cpu;
    for i in 0..31 {
        cpu.x[i] = w(REGS + i * 8);
    }
    cpu.set_sp(w(SP));
    cpu.pc = w(PC);
    let p = w(PSTATE);
    (cpu.n, cpu.z, cpu.c, cpu.v) = (p >> 31 & 1 != 0, p >> 30 & 1 != 0, p >> 29 & 1 != 0, p >> 28 & 1 != 0);
    let magic = u32::from_le_bytes(b[RESERVED..RESERVED + 4].try_into().unwrap());
    if magic == FPSIMD_MAGIC {
        cpu.fpsr = u32::from_le_bytes(b[RESERVED + 8..RESERVED + 12].try_into().unwrap()) as u64;
        cpu.fpcr = u32::from_le_bytes(b[RESERVED + 12..RESERVED + 16].try_into().unwrap()) as u64;
        for i in 0..32 {
            let at = RESERVED + 16 + i * 16;
            cpu.vr[i] = u128::from_le_bytes(b[at..at + 16].try_into().unwrap());
        }
    }
    cpu.excl = None;
    Ok(w(UC + 40) & !UNBLOCKABLE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Memory;

    #[test]
    fn frame_round_trips_every_register() {
        let mut m = Machine::new(Memory::new(0x1_0000, 1 << 20));
        for i in 0..31 {
            m.cpu.x[i] = 0x1000 + i as u64;
        }
        m.cpu.set_sp(0x8_0000);
        m.cpu.pc = 0x4_0000;
        (m.cpu.n, m.cpu.c) = (true, true);
        m.cpu.fpcr = 0x0300_0000;
        m.cpu.fpsr = 0x9f;
        for i in 0..32 {
            m.cpu.vr[i] = (i as u128) << 100 | 7;
        }
        let saved = m.cpu.clone();
        let act = SigAct { handler: 0x5_0000, flags: SA_RESTORER, restorer: 0x5_1000, mask: 0 };
        let top = m.cpu.sp();
        push_frame(&mut m, top, 10, Origin::Kernel, &act, 0xabc, AltStack::default()).unwrap();
        assert_eq!((m.cpu.pc, m.cpu.x[0], m.cpu.x[30]), (0x5_0000, 10, 0x5_1000));
        assert_eq!(m.cpu.sp() % 16, 0);
        assert_eq!(m.cpu.x[2], m.cpu.x[1] + 128);
        // The handler clobbers everything; sigreturn brings it all back.
        let frame = m.cpu.x[1];
        m.cpu.x = [0xdead; 32];
        m.cpu.x[31] = frame;
        m.cpu.vr = [0; 32];
        (m.cpu.n, m.cpu.z, m.cpu.c, m.cpu.v) = (false, true, false, true);
        let mask = pop_frame(&mut m).unwrap();
        assert_eq!(mask, 0xabc);
        assert_eq!(m.cpu.x, saved.x);
        assert_eq!((m.cpu.pc, m.cpu.n, m.cpu.z, m.cpu.c, m.cpu.v), (saved.pc, true, false, true, false));
        assert_eq!((m.cpu.vr, m.cpu.fpcr, m.cpu.fpsr), (saved.vr, saved.fpcr, saved.fpsr));
    }
}

/// The x86-64 signal frame (`struct rt_sigframe`): the return address,
/// `ucontext`, `siginfo`, then the FXSAVE area.
mod x64 {
    use super::*;

    const UC: usize = 8;
    /// `uc_mcontext` (`struct sigcontext`): r8..r15, rdi, rsi, rbp, rbx,
    /// rdx, rax, rcx, rsp, rip, eflags, cs/gs/fs/ss, err, trapno, oldmask,
    /// cr2, fpstate, reserved.
    const MCTX: usize = UC + 40;
    const SIGMASK: usize = MCTX + 256;
    const INFO: usize = UC + 304;
    const FP: usize = INFO + 128 + 16; // frames start 8 below a 64-byte boundary: this is on one
    const SIZE: usize = FP + 512;
    /// `Cpu::x` index for each sigcontext register, in sigcontext order.
    const ORDER: [usize; 16] = [8, 9, 10, 11, 12, 13, 14, 15, 7, 6, 5, 3, 2, 0, 1, 4];

    pub fn push_frame(m: &mut Machine, top: u64, sig: usize, origin: Origin, act: &SigAct, mask: u64, alt: AltStack) -> Result<(), u64> {
        // Skip the red zone, then align as on function entry (sp + 8 is a
        // multiple of 16); FP lands on a 64-byte boundary.
        let top = if alt.contains(top.wrapping_sub(1)) && top == alt.sp + alt.size { top } else { top - 128 };
        let frame = ((top - SIZE as u64) & !63) - 8;
        let mut b = vec![0u8; SIZE];
        let cpu = &m.cpu;
        put(&mut b, 0, &act.restorer.to_le_bytes());
        let st = AltStack { flags: if alt.size == 0 { SS_DISABLE } else if alt.contains(cpu.sp()) { SS_ONSTACK } else { 0 }, ..alt };
        put(&mut b, UC + 16, &st.to_bytes());
        for (k, &r) in ORDER.iter().enumerate() {
            put(&mut b, MCTX + k * 8, &cpu.x[r].to_le_bytes());
        }
        put(&mut b, MCTX + 128, &cpu.pc.to_le_bytes());
        put(&mut b, MCTX + 136, &(cpu.x[16] | 0x202).to_le_bytes());
        put(&mut b, MCTX + 144, &[0x33, 0, 0, 0, 0, 0, 0x2b, 0]); // cs, gs, fs, ss
        if let Origin::Fault { addr, .. } = origin {
            let trapno: u64 = if sig == SIGSEGV || sig == SIGBUS { 14 } else { 6 };
            put(&mut b, MCTX + 160, &trapno.to_le_bytes());
            put(&mut b, MCTX + 176, &addr.to_le_bytes()); // cr2
        }
        put(&mut b, MCTX + 168, &mask.to_le_bytes()); // oldmask
        put(&mut b, MCTX + 184, &(frame + FP as u64).to_le_bytes()); // fpstate
        put(&mut b, SIGMASK, &mask.to_le_bytes());
        put_siginfo(&mut b, INFO, sig, origin);
        // FXSAVE: fcw, mxcsr, mxcsr_mask, xmm0..15.
        put(&mut b, FP, &0x37fu16.to_le_bytes());
        let mxcsr = if cpu.fpcr == 0 { 0x1f80 } else { cpu.fpcr as u32 };
        put(&mut b, FP + 24, &mxcsr.to_le_bytes());
        put(&mut b, FP + 28, &0xffffu32.to_le_bytes());
        for i in 0..16 {
            put(&mut b, FP + 160 + i * 16, &cpu.vr[i].to_le_bytes());
        }
        m.load(frame, &b)?;
        let cpu = &mut m.cpu;
        cpu.x[7] = sig as u64;
        cpu.x[6] = frame + INFO as u64;
        cpu.x[2] = frame + UC as u64;
        cpu.x[0] = 0;
        cpu.set_sp(frame);
        cpu.x[16] &= !(1 << 10 | 1 << 8); // DF and TF clear
        cpu.pc = act.handler;
        Ok(())
    }

    /// `rt_sigreturn`: the handler's `ret` popped the return address, so
    /// the frame starts 8 bytes below the stack pointer.
    pub fn pop_frame(m: &mut Machine) -> Result<u64, u64> {
        let frame = m.cpu.sp() - 8;
        let b = m.mem.read_bytes(frame, SIZE)?;
        let w = |at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
        let fp = w(MCTX + 184);
        let cpu = &mut m.cpu;
        for (k, &r) in ORDER.iter().enumerate() {
            cpu.x[r] = w(MCTX + k * 8);
        }
        cpu.pc = w(MCTX + 128);
        // Only the status flags and DF come back from the frame.
        cpu.x[16] = cpu.x[16] & !0xdd5 | w(MCTX + 136) & 0xdd5;
        if fp != 0 {
            let f = m.mem.read_bytes(fp, 512)?;
            let cpu = &mut m.cpu;
            cpu.fpcr = u32::from_le_bytes(f[24..28].try_into().unwrap()) as u64;
            for i in 0..16 {
                cpu.vr[i] = u128::from_le_bytes(f[160 + i * 16..176 + i * 16].try_into().unwrap());
            }
        }
        Ok(w(SIGMASK) & !UNBLOCKABLE)
    }
}
