//! x86-64 guests on the hypervisor ([`crate::whp`]).
//!
//! One partition with one virtual processor runs every x86-64 process in
//! turn. The guest only ever runs in ring 3 with no kernel:
//!
//! - Its registers live in [`Cpu`] between runs (so the Linux layer can
//!   switch threads, fork and clone as it does for ARM64): `x[0..16]` are
//!   rax, rcx, rdx, rbx, rsp, rbp, rsi, rdi, r8..r15 (x86 order), `pc` is
//!   rip, `x[16]` rflags, `tpidr_el0` the FS base, `x[17]` the GS base,
//!   `vr[0..16]` xmm0..15 and `fpcr` MXCSR.
//! - Memory is [`crate::frames`] mapped into the partition; each address
//!   space's page tables ([`crate::gpt`]) fill from page faults.
//! - `syscall` raises #UD (EFER.SCE is clear) and comes back as
//!   [`Exit::Svc`], with rip past the instruction.
//! - Time slices: a watchdog thread cancels runs that go on too long, and
//!   guest time counts as instructions at the scheduler's rate.

use crate::machine::{Cpu, Exit, Fault, Machine};

/// Registers moved between [`Cpu`] and the processor on every run.
#[cfg(windows)]
const GPRS: [u32; 18] = {
    use crate::whp::reg::*;
    [RAX, RCX, RDX, RBX, RSP, RBP, RSI, RDI, R8, R9, R10, R11, R12, R13, R14, R15, RIP, RFLAGS]
};

/// The x86 register index of the stack pointer in `Cpu::x`.
pub const RSP: usize = 4;

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::whp::{reg, Exit as VmExit, Value, Vm, PF, UD};
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;

    // More register names (WHV_REGISTER_NAME).
    const XMM0: u32 = 0x1000;
    const MXCSR_REG: u32 = 0x1019; // XmmControlStatus
    const FS_BASE_SEG: u32 = reg::FS;
    const GS_BASE_SEG: u32 = reg::GS;

    struct Engine {
        vm: Vm,
        /// When the current run started (ns since `epoch`), 0 when idle.
        running: Arc<AtomicU64>,
        stop: Arc<AtomicBool>,
        epoch: std::time::Instant,
        /// Longest run before the watchdog cancels it.
        slice_ns: Arc<AtomicU64>,
    }

    thread_local! {
        static ENGINE: RefCell<Option<Result<Engine, String>>> = const { RefCell::new(None) };
    }

    fn engine() -> Result<Engine, String> {
        let vm = Vm::new()?;
        // Map every frame chunk, now and from now on.
        let part = vm.mapper();
        for (p, gpa, size) in crate::frames::watch(Box::new(move |p, gpa, size| {
            let _ = unsafe { part.map(p, gpa, size as u64) };
        })) {
            unsafe { vm.map(p, gpa, size as u64, crate::whp::MAP_R | crate::whp::MAP_W | crate::whp::MAP_X)? };
        }
        let (_, sys) = crate::frames::alloc(true);
        vm.setup_long_mode(0, sys)?;
        let running = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let slice_ns = Arc::new(AtomicU64::new(2_000_000));
        let epoch = std::time::Instant::now();
        // The watchdog: cancel a run older than the slice.
        {
            let (running, stop, slice, cancel) = (running.clone(), stop.clone(), slice_ns.clone(), vm.canceler());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_micros(500));
                    let start = running.load(Ordering::Relaxed);
                    if start != 0 && (epoch.elapsed().as_nanos() as u64).saturating_sub(start) > slice.load(Ordering::Relaxed) {
                        cancel.cancel();
                    }
                }
            });
        }
        Ok(Engine { vm, running, stop, epoch, slice_ns })
    }

    impl Drop for Engine {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    fn load(vm: &Vm, cpu: &Cpu, cr3: u64) -> Result<(), String> {
        let mut regs: Vec<(u32, Value)> = Vec::with_capacity(48);
        for (k, &r) in GPRS.iter().enumerate() {
            let v = match k {
                16 => cpu.pc,
                17 => cpu.x[16] | 0x202, // IF and the reserved bit stay set
                _ => cpu.x[k],
            };
            regs.push((r, Value::u64(v)));
        }
        regs.push((FS_BASE_SEG, Value::segment(cpu.tpidr_el0, 0xffff_ffff, crate::whp::SEL_DATA3, crate::whp::ATTR_DATA3)));
        regs.push((GS_BASE_SEG, Value::segment(cpu.x[17], 0xffff_ffff, crate::whp::SEL_DATA3, crate::whp::ATTR_DATA3)));
        for i in 0..16 {
            let v = cpu.vr[i];
            regs.push((XMM0 + i as u32, Value([v as u64, (v >> 64) as u64])));
        }
        // XmmControlStatus: last data pointer, then MXCSR and its mask.
        let mxcsr = if cpu.fpcr == 0 { 0x1f80 } else { cpu.fpcr };
        regs.push((MXCSR_REG, Value([0, mxcsr | 0xffff << 32])));
        regs.push((reg::CR3, Value::u64(cr3)));
        vm.set(&regs)
    }

    fn save(vm: &Vm, cpu: &mut Cpu) -> Result<(), String> {
        let mut names: Vec<u32> = GPRS.to_vec();
        names.push(FS_BASE_SEG);
        names.push(GS_BASE_SEG);
        names.extend((0..16).map(|i| XMM0 + i));
        names.push(MXCSR_REG);
        let v = vm.get(&names)?;
        for k in 0..16 {
            cpu.x[k] = v[k].0[0];
        }
        cpu.pc = v[16].0[0];
        cpu.x[16] = v[17].0[0];
        cpu.tpidr_el0 = v[18].0[0];
        cpu.x[17] = v[19].0[0];
        for i in 0..16 {
            let x = v[20 + i].0;
            cpu.vr[i] = x[0] as u128 | (x[1] as u128) << 64;
        }
        cpu.fpcr = v[36].0[1] & 0xffff_ffff;
        Ok(())
    }

    /// Run `m` (an x86-64 machine) for about `budget` instructions' worth
    /// of time.
    pub fn run(m: &mut Machine, budget: u64) -> Result<Exit, Fault> {
        ENGINE.with(|e| {
            let mut e = e.borrow_mut();
            let e = e.get_or_insert_with(engine);
            let e = match e {
                Ok(e) => e,
                Err(msg) => panic!("x86-64 programs need the hypervisor: {msg}"),
            };
            run_on(e, m, budget)
        })
    }

    fn run_on(e: &mut Engine, m: &mut Machine, budget: u64) -> Result<Exit, Fault> {
        let fail = |msg: String| -> Fault {
            eprintln!("[hv] {msg}");
            Fault::Undefined { pc: 0, insn: 0 }
        };
        let cr3 = m.mem.gpt.borrow_mut().get_or_insert_with(crate::gpt::Gpt::new).cr3();
        load(&e.vm, &m.cpu, cr3).map_err(fail)?;
        if let Some(g) = m.mem.gpt.borrow_mut().as_mut() {
            g.stale = false; // loading CR3 flushed the TLB
        }
        let ns_per = crate::linux::NS_PER_INSN;
        e.slice_ns.store(budget.saturating_mul(ns_per).clamp(1_000_000, 20_000_000), Ordering::Relaxed);
        let t0 = std::time::Instant::now();
        let account = |m: &mut Machine| m.retired += (t0.elapsed().as_nanos() as u64 / ns_per).max(1);
        loop {
            let stale = m.mem.gpt.borrow().as_ref().is_some_and(|g| g.stale);
            if stale {
                e.vm.set(&[(reg::CR3, Value::u64(cr3))]).map_err(fail)?;
                m.mem.gpt.borrow_mut().as_mut().unwrap().stale = false;
            }
            e.running.store((e.epoch.elapsed().as_nanos() as u64).max(1), Ordering::Relaxed);
            let exit = e.vm.run();
            e.running.store(0, Ordering::Relaxed);
            let exit = exit.map_err(fail)?;
            match exit {
                VmExit::Exception { vector: PF, error, param, .. } => {
                    // Error code: bit 1 write, bit 4 instruction fetch.
                    if m.mem.guest_fault(param, error & 2 != 0, error & 16 != 0) {
                        continue;
                    }
                    save(&e.vm, &mut m.cpu).map_err(fail)?;
                    account(m);
                    return Err(Fault::Unmapped { addr: param, pc: m.cpu.pc });
                }
                VmExit::Exception { vector: UD, ref bytes, rip, .. } if bytes.starts_with(&[0x0f, 0x05]) => {
                    save(&e.vm, &mut m.cpu).map_err(fail)?;
                    m.cpu.pc = rip + 2;
                    account(m);
                    return Ok(Exit::Svc(0));
                }
                VmExit::Exception { vector, rip, ref bytes, .. } => {
                    save(&e.vm, &mut m.cpu).map_err(fail)?;
                    account(m);
                    let insn = bytes.iter().take(4).enumerate().fold(0u32, |a, (i, &b)| a | (b as u32) << (8 * i));
                    return Err(match vector {
                        // #GP and #SS: a bad address (non-canonical) or a privileged instruction.
                        13 | 12 => Fault::Unmapped { addr: 0, pc: rip },
                        _ => Fault::Undefined { pc: rip, insn },
                    });
                }
                VmExit::Canceled => {
                    save(&e.vm, &mut m.cpu).map_err(fail)?;
                    account(m);
                    return Ok(Exit::Limit);
                }
                VmExit::Memory { gpa, gva, rip, .. } => {
                    save(&e.vm, &mut m.cpu).map_err(fail)?;
                    return Err(fail(format!("guest-physical {gpa:#x} (virtual {gva:#x}) is not mapped, at {rip:#x}")));
                }
                VmExit::Other { reason, rip } => {
                    save(&e.vm, &mut m.cpu).map_err(fail)?;
                    return Err(fail(format!("unexpected exit {reason:#x} at {rip:#x}")));
                }
            }
        }
    }
}

#[cfg(windows)]
pub use imp::run;

#[cfg(not(windows))]
pub fn run(_: &mut Machine, _: u64) -> Result<Exit, Fault> {
    panic!("x86-64 programs need the Windows hypervisor");
}
