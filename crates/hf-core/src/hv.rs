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
        /// The registers the virtual processor holds (as `load` would set
        /// them), from the last load or save: a load sets only what differs.
        held: Option<Vec<(u32, Value)>>,
        /// The guest's time stamp counter less the host's, and the length
        /// of a tick (ns * 2^32).
        tsc_offset: u64,
        tick: u64,
    }

    fn tsc() -> u64 {
        // SAFETY: every x86-64 processor has it.
        unsafe { std::arch::x86_64::_rdtsc() }
    }

    /// The length of a counter tick in ns * 2^32, measured once.
    fn tick() -> u64 {
        static TICK: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        *TICK.get_or_init(|| {
            let (t, c) = (std::time::Instant::now(), tsc());
            std::thread::sleep(std::time::Duration::from_millis(20));
            let (ns, ticks) = (t.elapsed().as_nanos(), (tsc() - c) as u128);
            ((ns << 32) / ticks) as u64
        })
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
        // The guest's counter, read between two reads of the host's: the
        // offset is taken from the earlier one, so a time computed in the
        // guest is never ahead of the host's.
        let mut best = (u64::MAX, 0);
        for _ in 0..20 {
            let a = tsc();
            let g = vm.get(&[0x2000])?[0].0[0]; // WHvX64RegisterTsc
            best = best.min((tsc() - a, g.wrapping_sub(a)));
        }
        Ok(Engine { vm, running, stop, epoch, slice_ns, held: None, tsc_offset: best.1, tick: tick() })
    }

    impl Drop for Engine {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    /// Set the registers of `cpu` that differ from what the processor holds.
    /// `flush`: write CR3 even if unchanged, to flush the TLB after page
    /// table entries were cleared or downgraded.
    fn load(e: &mut Engine, cpu: &Cpu, cr3: u64, flush: bool) -> Result<(), String> {
        let mut regs = image(cpu, cr3);
        if cpu.fp_in_vm {
            // The processor holds this thread's vector registers already.
            if let Some(h) = &e.held {
                regs[FP_AT..FP_AT + 17].copy_from_slice(&h[FP_AT..FP_AT + 17]);
            }
        }
        let changed: Vec<(u32, Value)> = match &e.held {
            Some(h) => regs.iter().zip(h).filter(|(a, b)| (flush && a.0 == reg::CR3) || a.1 .0 != b.1 .0).map(|(a, _)| *a).collect(),
            None => regs.clone(),
        };
        if !changed.is_empty() {
            e.held = None; // unknown if the set fails
            e.vm.set(&changed)?;
        }
        e.held = Some(regs);
        Ok(())
    }

    /// Where XMM0..15 and MXCSR are in [`image`].
    const FP_AT: usize = 20;
    /// Stands for a vector register's unknown value in `held`.
    const UNKNOWN: Value = Value([0xdead_beef_dead_beef, 0x5a5a_5a5a_5a5a_5a5a]);

    /// The register values `cpu` stands for, in a fixed order.
    fn image(cpu: &Cpu, cr3: u64) -> Vec<(u32, Value)> {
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
        regs
    }

    /// Read the processor's registers into `cpu`, and remember them as held.
    fn save(e: &mut Engine, cpu: &mut Cpu, cr3: u64) -> Result<(), String> {
        save_regs(&e.vm, cpu)?;
        let mut h = image(cpu, cr3);
        for r in &mut h[FP_AT..FP_AT + 17] {
            r.1 = UNKNOWN;
        }
        e.held = Some(h);
        cpu.fp_in_vm = true;
        Ok(())
    }

    /// Fetch the vector registers left in the processor into `cpu`.
    pub fn sync_fp(cpu: &mut Cpu) {
        ENGINE.with(|e| {
            let mut e = e.borrow_mut();
            let Some(Ok(e)) = e.as_mut() else { return };
            let mut names: Vec<u32> = (0..16).map(|i| XMM0 + i).collect();
            names.push(MXCSR_REG);
            let v = e.vm.get(&names).expect("reading the vector registers");
            for i in 0..16 {
                let x = v[i].0;
                cpu.vr[i] = x[0] as u128 | (x[1] as u128) << 64;
            }
            cpu.fpcr = v[16].0[1] & 0xffff_ffff;
            if let Some(h) = e.held.as_mut() {
                h[FP_AT..FP_AT + 17].copy_from_slice(&v.iter().zip(&names).map(|(v, n)| (*n, *v)).collect::<Vec<_>>());
            }
        });
        cpu.fp_in_vm = false;
    }

    fn save_regs(vm: &Vm, cpu: &mut Cpu) -> Result<(), String> {
        let mut names: Vec<u32> = GPRS.to_vec();
        names.push(FS_BASE_SEG);
        names.push(GS_BASE_SEG);
        let v = vm.get(&names)?;
        for k in 0..16 {
            cpu.x[k] = v[k].0[0];
        }
        cpu.pc = v[16].0[0];
        cpu.x[16] = v[17].0[0];
        cpu.tpidr_el0 = v[18].0[0];
        cpu.x[17] = v[19].0[0];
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
        let st = super::stats::on();
        let tl = std::time::Instant::now();
        let flush = m.mem.gpt.borrow().as_ref().is_some_and(|g| g.stale);
        load(e, &m.cpu, cr3, flush).map_err(fail)?;
        if st {
            super::stats::add(&super::stats::RUNS, 1);
            super::stats::add(&super::stats::LOAD_NS, tl.elapsed().as_nanos() as u64);
        }
        if let Some(g) = m.mem.gpt.borrow_mut().as_mut() {
            g.stale = false; // loading CR3 flushed the TLB
        }
        let ns_per = crate::linux::NS_PER_INSN;
        e.slice_ns.store(budget.saturating_mul(ns_per).clamp(1_000_000, 20_000_000), Ordering::Relaxed);
        let (t0, tick) = (tsc(), e.tick);
        crate::vdso::enter(t0.wrapping_add(e.tsc_offset), tick);
        // (Rounded up: the clock must not fall behind what the guest read.)
        let account = |m: &mut Machine| m.retired += ((((tsc() - t0) as u128 * tick as u128) >> 32) as u64).div_ceil(ns_per).max(1);
        loop {
            let stale = m.mem.gpt.borrow().as_ref().is_some_and(|g| g.stale);
            if stale {
                if st {
                    super::stats::add(&super::stats::CR3, 1);
                }
                e.vm.set(&[(reg::CR3, Value::u64(cr3))]).map_err(fail)?;
                m.mem.gpt.borrow_mut().as_mut().unwrap().stale = false;
            }
            e.running.store((e.epoch.elapsed().as_nanos() as u64).max(1), Ordering::Relaxed);
            let tv = std::time::Instant::now();
            let exit = e.vm.run();
            e.running.store(0, Ordering::Relaxed);
            if st {
                super::stats::add(&super::stats::VM_NS, tv.elapsed().as_nanos() as u64);
            }
            let exit = exit.map_err(fail)?;
            match exit {
                VmExit::Exception { vector: PF, error, param, .. } => {
                    // Error code: bit 1 write, bit 4 instruction fetch.
                    let tp = std::time::Instant::now();
                    let ok = m.mem.guest_fault(param, error & 2 != 0, error & 16 != 0);
                    if st {
                        super::stats::add(&super::stats::PF, 1);
                        super::stats::add(&super::stats::PF_NS, tp.elapsed().as_nanos() as u64);
                    }
                    if ok {
                        continue;
                    }
                    save(e, &mut m.cpu, cr3).map_err(fail)?;
                    account(m);
                    return Err(Fault::Unmapped { addr: param, pc: m.cpu.pc });
                }
                VmExit::Exception { vector: UD, ref bytes, rip, .. } if bytes.starts_with(&[0x0f, 0x05]) => {
                    let ts = std::time::Instant::now();
                    save(e, &mut m.cpu, cr3).map_err(fail)?;
                    if st {
                        super::stats::add(&super::stats::SVC, 1);
                        super::stats::add(&super::stats::SAVE_NS, ts.elapsed().as_nanos() as u64);
                    }
                    m.cpu.pc = rip + 2;
                    account(m);
                    return Ok(Exit::Svc(0));
                }
                VmExit::Exception { vector, rip, ref bytes, .. } => {
                    save(e, &mut m.cpu, cr3).map_err(fail)?;
                    account(m);
                    let insn = bytes.iter().take(4).enumerate().fold(0u32, |a, (i, &b)| a | (b as u32) << (8 * i));
                    return Err(match vector {
                        // #GP and #SS: a bad address (non-canonical) or a privileged instruction.
                        13 | 12 => Fault::Unmapped { addr: 0, pc: rip },
                        _ => Fault::Undefined { pc: rip, insn },
                    });
                }
                VmExit::Canceled => {
                    if st {
                        super::stats::add(&super::stats::CANCEL, 1);
                    }
                    save(e, &mut m.cpu, cr3).map_err(fail)?;
                    account(m);
                    return Ok(Exit::Limit);
                }
                VmExit::Memory { gpa, gva, rip, .. } => {
                    save(e, &mut m.cpu, cr3).map_err(fail)?;
                    return Err(fail(format!("guest-physical {gpa:#x} (virtual {gva:#x}) is not mapped, at {rip:#x}")));
                }
                VmExit::Other { reason, rip } => {
                    save(e, &mut m.cpu, cr3).map_err(fail)?;
                    return Err(fail(format!("unexpected exit {reason:#x} at {rip:#x}")));
                }
            }
        }
    }
}

#[cfg(windows)]
pub use imp::{run, sync_fp};

#[cfg(not(windows))]
pub fn sync_fp(_: &mut crate::machine::Cpu) {}

#[cfg(not(windows))]
pub fn run(_: &mut Machine, _: u64) -> Result<Exit, Fault> {
    panic!("x86-64 programs need the Windows hypervisor");
}

/// Counters for `HF_HVSTATS=1`: where the time of an x86-64 run goes.
pub mod stats {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::sync::Mutex;
    pub static RUNS: AtomicU64 = AtomicU64::new(0);
    pub static LOAD_NS: AtomicU64 = AtomicU64::new(0);
    pub static SAVE_NS: AtomicU64 = AtomicU64::new(0);
    pub static VM_NS: AtomicU64 = AtomicU64::new(0);
    pub static PF: AtomicU64 = AtomicU64::new(0);
    pub static PF_NS: AtomicU64 = AtomicU64::new(0);
    pub static SVC: AtomicU64 = AtomicU64::new(0);
    pub static CANCEL: AtomicU64 = AtomicU64::new(0);
    pub static CR3: AtomicU64 = AtomicU64::new(0);
    pub static SCHED: AtomicU64 = AtomicU64::new(0);
    pub static SCHED_NS: AtomicU64 = AtomicU64::new(0);
    pub static WAKE: AtomicU64 = AtomicU64::new(0);
    pub static WAKE_NS: AtomicU64 = AtomicU64::new(0);
    /// syscall number -> (count, host ns)
    pub static SYS: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

    pub fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("HF_HVSTATS").is_some())
    }

    pub fn add(c: &AtomicU64, v: u64) {
        c.fetch_add(v, Relaxed);
    }

    pub fn syscall(nr: u64, ns: u64) {
        let mut s = SYS.lock().unwrap();
        let i = nr.min(1023) as usize;
        if s.len() <= i {
            s.resize(i + 1, (0, 0));
        }
        s[i].0 += 1;
        s[i].1 += ns;
    }

    /// Tagged timings (tag -> (count, ns)).
    pub static TAGS: Mutex<Vec<(&'static str, u64, u64)>> = Mutex::new(Vec::new());

    pub fn tag(t: &'static str, ns: u64) {
        let mut v = TAGS.lock().unwrap();
        match v.iter_mut().find(|x| x.0 == t) {
            Some(x) => {
                x.1 += 1;
                x.2 += ns;
            }
            None => v.push((t, 1, ns)),
        }
    }

    pub fn report() -> String {
        if !on() {
            return String::new();
        }
        let g = |c: &AtomicU64| c.load(Relaxed);
        let ms = |c: &AtomicU64| c.load(Relaxed) as f64 / 1e6;
        let mut s = format!(
            "[hv] {} runs: load {:.0} ms, save {:.0} ms, in VM {:.0} ms; {} page faults ({:.0} ms handling), {} syscalls, {} slices ended, {} CR3 reloads\n",
            g(&RUNS), ms(&LOAD_NS), ms(&SAVE_NS), ms(&VM_NS), g(&PF), ms(&PF_NS), g(&SVC), g(&CANCEL), g(&CR3)
        );
        s += &format!("[hv] {} schedules: {:.0} ms, of it {} scans for ready threads: {:.0} ms\n", g(&SCHED), ms(&SCHED_NS), g(&WAKE), ms(&WAKE_NS));
        let sys = SYS.lock().unwrap();
        let mut v: Vec<(usize, (u64, u64))> = sys.iter().copied().enumerate().filter(|x| x.1 .0 > 0).collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.1 .1));
        let total: u64 = v.iter().map(|x| x.1 .1).sum();
        s += &format!("[hv] syscall handling {:.0} ms; top (x86 nr: count, ms):", total as f64 / 1e6);
        for (nr, (n, ns)) in v.iter().take(15) {
            s += &format!(" {nr}:{n},{:.0}", *ns as f64 / 1e6);
        }
        v.sort_by_key(|x| std::cmp::Reverse(x.1 .0));
        s += "\n[hv] most frequent (x86 nr: count, ms):";
        for (nr, (n, ns)) in v.iter().take(20) {
            s += &format!(" {nr}:{n},{:.0}", *ns as f64 / 1e6);
        }
        s += "\n[hv] by kind (count, ms):";
        for (t, n, ns) in TAGS.lock().unwrap().iter() {
            s += &format!(" {t}:{n},{:.0}", *ns as f64 / 1e6);
        }
        s += "\n";
        s
    }
}
