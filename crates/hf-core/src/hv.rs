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
//! - Vector registers: reading or writing XMM registers through the
//!   hypervisor costs about 10 us each way, so a thread switch doesn't. The
//!   outgoing thread's are left in the processor ([`park_fp`]), and the
//!   next run starts in a code page of HyperFluid's, mapped at the top of
//!   every address space (which Linux programs never use; ring 3 can't
//!   reach it): `fxsave` there sets them aside, `fxrstor` loads the
//!   incoming thread's, and `iretq` goes on to its code in ring 3.
//!   CR3 is loaded there too, when the address space changes or its TLB
//!   entries must go: through the hypervisor that costs 4-5 us.
//!   `HF_FXSWAP=0` uses the hypervisor calls instead.
//! - Several virtual processors (`HF_CPUS`): the Linux layer stays on one
//!   thread. It hands runnable threads to workers, one per processor, which
//!   only set registers, run the guest and read them back ([`start`]); what
//!   the guest stopped for is seen to on the one thread again
//!   ([`complete`]). A processor's TLB is flushed when the page tables have
//!   changed since it last used them ([`crate::gpt::Gpt::generation`]), and
//!   frames freed while others run wait for them ([`crate::frames`]).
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
        /// Owns the partition.
        _vm: Vm,
        cpus: Vec<Vcpu>,
        stop: Arc<AtomicBool>,
        /// The length of a counter tick (ns * 2^32).
        tick: u64,
        /// Set-aside vector registers (fxsave images), by park number.
        parked: std::collections::HashMap<u64, Box<[u8; 512]>>,
        next_park: u64,
    }

    /// One virtual processor.
    struct Vcpu {
        runner: Runner,
        /// The registers the virtual processor holds (as `prepare` would set
        /// them), from the last load or save: a load sets only what differs.
        held: Option<Regs>,
        /// The page table generation its TLB was last flushed for.
        tlb: u64,
        /// Whether the page tables CR3 has still exist: the switch starts
        /// on those it finds.
        space: std::rc::Weak<()>,
        /// The guest's time stamp counter less the host's.
        tsc_offset: u64,
        /// The code and data pages of the vector register switch (host
        /// address, guest-physical address).
        swap: Option<((*mut u8, u64), (*mut u8, u64))>,
        /// The parked thread whose vector registers the processor holds
        /// (0: none).
        held_fp: u64,
        /// Its registers are being set aside by the current run.
        saving: u64,
        /// The thread that runs it beside this one.
        worker: Option<Worker>,
        /// The run going on there (see [`crate::frames::run_started`]).
        flight: Option<u64>,
        /// Counter ticks the guest has had since the thread got the processor.
        ran: u64,
    }

    /// What it takes to run the guest on a processor, on whatever thread.
    struct Runner {
        vm: Vm,
        /// The page of its switch code (0: none).
        swap_va: u64,
        /// When the current run started (ns since `epoch`), 0 when idle.
        running: Arc<AtomicU64>,
        epoch: std::time::Instant,
        /// Longest run before the watchdog cancels it.
        slice_ns: Arc<AtomicU64>,
    }

    /// Registers to set before a run.
    struct Job {
        regs: [(u32, Value); REGS + 2],
        n: usize,
    }

    /// How a run ended.
    struct Done {
        exit: Result<VmExit, String>,
        rip: u64,
        /// The registers of [`SAVED`], but after a page fault (most are
        /// followed by another run).
        regs: Option<[Value; 20]>,
        /// Counter ticks it took.
        ran: u64,
    }

    struct Worker {
        slot: Arc<Slot>,
        thread: std::thread::Thread,
    }

    /// Where a processor's worker and the Linux layer's thread meet: `job`
    /// is the worker's while `state` is `GO`, `done` the other's when `DONE`.
    struct Slot {
        state: std::sync::atomic::AtomicU32,
        job: std::cell::UnsafeCell<Job>,
        done: std::cell::UnsafeCell<Done>,
    }

    // SAFETY: `state` says whose the cells are.
    unsafe impl Sync for Slot {}
    unsafe impl Send for Slot {}

    const FREE: u32 = 0;
    const GO: u32 = 1;
    const DONE: u32 = 2;

    /// The Linux layer's thread waits on [`done_event`].
    static ASLEEP: AtomicBool = AtomicBool::new(false);

    /// Set when a run ends while the Linux layer waits for one.
    pub fn done_event() -> *mut std::ffi::c_void {
        static EVENT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        // SAFETY: an auto-reset event of this process.
        *EVENT.get_or_init(|| unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) } as usize) as _
    }

    /// End a wait for [`done_event`].
    pub fn wake() {
        // SAFETY: an event of this process.
        unsafe { SetEvent(done_event()) };
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateEventW(security: *const std::ffi::c_void, manual: i32, initial: i32, name: *const u16) -> *mut std::ffi::c_void;
        fn SetEvent(h: *mut std::ffi::c_void) -> i32;
    }

    /// A worker: runs what it is given until the engine goes.
    fn work(slot: &Slot, r: &Runner, stop: &AtomicBool) {
        loop {
            // (Most work comes within microseconds; waking a thread takes
            // longer.)
            let t = std::time::Instant::now();
            while slot.state.load(Ordering::Acquire) != GO {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                if t.elapsed().as_micros() < 50 {
                    std::hint::spin_loop();
                } else {
                    std::thread::park_timeout(std::time::Duration::from_millis(100));
                }
            }
            // SAFETY: `GO`: the cells are this thread's.
            unsafe { *slot.done.get() = r.exec(&*slot.job.get()) };
            slot.state.store(DONE, Ordering::SeqCst);
            if ASLEEP.swap(false, Ordering::SeqCst) {
                unsafe { SetEvent(done_event()) };
            }
        }
    }

    impl Runner {
        /// Set the job's registers, and run until the guest needs something.
        fn exec(&self, job: &Job) -> Done {
            let st = super::stats::on();
            let fail = |e| Done { exit: Err(e), rip: 0, regs: None, ran: 0 };
            if job.n > 0 {
                if let Err(e) = self.vm.set(&job.regs[..job.n]) {
                    return fail(e);
                }
            }
            let t0 = tsc();
            let (exit, rip) = loop {
                self.running.store((self.epoch.elapsed().as_nanos() as u64).max(1), Ordering::Relaxed);
                let exit = self.vm.run();
                self.running.store(0, Ordering::Relaxed);
                let exit = match exit {
                    Ok(e) => e,
                    Err(e) => return fail(e),
                };
                let rip = match exit {
                    VmExit::Exception { rip, .. } | VmExit::Memory { rip, .. } | VmExit::Other { rip, .. } => rip,
                    VmExit::Canceled => match self.vm.get(&[reg::RIP]) {
                        Ok(v) => v[0].0[0],
                        Err(e) => return fail(e),
                    },
                };
                if !(matches!(exit, VmExit::Canceled) && self.in_swap(rip)) {
                    break (exit, rip);
                } // (else let the switch finish)
            };
            let ran = tsc() - t0;
            if st {
                super::stats::add(&super::stats::VM_NS, (ran as u128 * tick() as u128 >> 32) as u64);
            }
            let mut regs = None;
            if !matches!(exit, VmExit::Exception { vector: PF, .. }) && !self.in_swap(rip) {
                match self.saved() {
                    Ok(v) => regs = Some(v),
                    Err(e) => return fail(e),
                }
            }
            Done { exit: Ok(exit), rip, regs, ran }
        }

        fn in_swap(&self, rip: u64) -> bool {
            self.swap_va != 0 && rip & !0xfff == self.swap_va
        }

        /// The registers of [`SAVED`].
        fn saved(&self) -> Result<[Value; 20], String> {
            let ts = super::stats::on().then(std::time::Instant::now);
            let mut v = [Value::default(); 20];
            self.vm.get_into(&SAVED, &mut v)?;
            if let Some(t) = ts {
                super::stats::add(&super::stats::SAVE_NS, t.elapsed().as_nanos() as u64);
            }
            Ok(v)
        }
    }

    /// Where the switch's code and data pages are (its instructions
    /// sign-extend a 32-bit address: the top 2 GiB).
    /// This is the first processor's code page; its data page follows, then
    /// the other processors'.
    const SWAP: u64 = 0xffff_ffff_ff00_0000;
    /// In the data page: the outgoing image, the incoming one, the new CR3,
    /// the incoming rax, what `iretq` takes, whether the outgoing image is
    /// complete, and the descriptor table.
    const OUT: usize = 0;
    const IN: usize = 0x200;
    const NEW_CR3: usize = 0x400;
    const NEW_RAX: usize = 0x408;
    const FRAME: usize = 0x410;
    const SAVED_FP: usize = 0x7f8;
    const GDT: usize = 0x800;
    /// Ring 0 while in the switch.
    const SEL_CODE0: u16 = 0x10;
    const SEL_DATA0: u16 = 0x18;

    /// The switch's code, for the data page at `at`. It is entered at 0
    /// (`fxsave [OUT]; mov byte [SAVED_FP], 1`), 16 (`fxrstor [IN]`) or 24
    /// (no vector registers to exchange), and goes on with `mov rax,
    /// [NEW_CR3]; mov cr3, rax`; or at 0x80 more, without that. Then `mov
    /// rax, [NEW_RAX]; mov rsp, FRAME; iretq`.
    fn swap_code(at: u64) -> Vec<u8> {
        let d = |k: usize| ((at as u32).wrapping_add(k as u32)).to_le_bytes();
        let half = |cr3: bool| {
            let mut c = vec![0x0f, 0xae, 0x04, 0x25];
            c.extend(d(OUT));
            c.extend([0xc6, 0x04, 0x25]);
            c.extend(d(SAVED_FP));
            c.push(1);
            c.extend([0x0f, 0xae, 0x0c, 0x25]);
            c.extend(d(IN));
            if cr3 {
                c.extend([0x48, 0x8b, 0x04, 0x25]);
                c.extend(d(NEW_CR3));
                c.extend([0x0f, 0x22, 0xd8]);
            }
            c.extend([0x48, 0x8b, 0x04, 0x25]);
            c.extend(d(NEW_RAX));
            c.extend([0x48, 0xc7, 0xc4]);
            c.extend(d(FRAME));
            c.extend([0x48, 0xcf]);
            c
        };
        let mut c = half(true);
        c.resize(WITHOUT_CR3 as usize, 0xcc);
        c.extend(half(false));
        c
    }

    const LOAD_ONLY: u64 = 16;
    const NO_VECTORS: u64 = 24;
    const WITHOUT_CR3: u64 = 0x80;

    /// The descriptors of the four segments in use, by selector (`iretq`
    /// reads ring 3's; marked accessed, so that the processor needn't).
    fn gdt() -> [u64; 10] {
        use crate::whp::{ATTR_CODE3, ATTR_DATA3, SEL_CODE3, SEL_DATA3};
        // Flat, 4 GiB: the attributes' bits 0-7 and 12-15 go in 40-55.
        let flat = |attr: u16| 0x000f_0000_0000_ffff | (attr as u64) << 40;
        let mut g = [0; 10];
        for (sel, attr) in [(SEL_CODE3, ATTR_CODE3), (SEL_DATA3, ATTR_DATA3), (SEL_CODE0, ATTR_CODE0), (SEL_DATA0, ATTR_DATA0)] {
            g[sel as usize / 8] = flat(attr);
        }
        g
    }

    const ATTR_CODE0: u16 = 0xA09B;
    const ATTR_DATA0: u16 = 0xC093;

    /// The segments of ring 0 or 3.
    fn ring(r: u32) -> [(u32, Value); 2] {
        use crate::whp::{ATTR_CODE3, ATTR_DATA3, SEL_CODE3, SEL_DATA3};
        let (cs, ca, ss, sa) = if r == 0 { (SEL_CODE0, ATTR_CODE0, SEL_DATA0, ATTR_DATA0) } else { (SEL_CODE3, ATTR_CODE3, SEL_DATA3, ATTR_DATA3) };
        [(reg::CS, Value::segment(0, 0xffff_ffff, cs, ca)), (reg::SS, Value::segment(0, 0xffff_ffff, ss, sa))]
    }

    /// The fxsave image of `cpu`'s vector registers (x87 state at reset).
    fn fx_image(cpu: &Cpu) -> Box<[u8; 512]> {
        let mut b = Box::new([0u8; 512]);
        b[0..2].copy_from_slice(&0x37fu16.to_le_bytes());
        let mxcsr = if cpu.fpcr == 0 { 0x1f80 } else { cpu.fpcr as u32 };
        b[24..28].copy_from_slice(&mxcsr.to_le_bytes());
        for i in 0..16 {
            b[160 + i * 16..176 + i * 16].copy_from_slice(&cpu.vr[i].to_le_bytes());
        }
        b
    }

    fn fx_decode(b: &[u8; 512], cpu: &mut Cpu) {
        cpu.fpcr = u32::from_le_bytes(b[24..28].try_into().unwrap()) as u64;
        for i in 0..16 {
            cpu.vr[i] = u128::from_le_bytes(b[160 + i * 16..176 + i * 16].try_into().unwrap());
        }
    }

    /// Leave `cpu`'s vector registers in the processor until it is
    /// replaced, and set aside then.
    pub fn park_fp(cpu: &mut Cpu) {
        let parked = ENGINE.with(|e| {
            let mut e = e.borrow_mut();
            let Some(Ok(e)) = e.as_mut() else { return false };
            let v = &mut e.cpus[cpu.vcpu as usize];
            if v.flight.is_some() {
                return true; // it is running: they stay there
            }
            if v.swap.is_none() || v.held_fp != 0 {
                return false;
            }
            e.next_park += 1;
            v.held_fp = e.next_park;
            cpu.fp_parked = e.next_park;
            cpu.fp_in_vm = false;
            true
        });
        if !parked {
            sync_fp(cpu);
        }
    }

    impl Engine {
        /// The vector registers parked as `k`, wherever they are.
        fn take_park(&mut self, k: u64) -> Option<Box<[u8; 512]>> {
            if let Some(img) = self.parked.remove(&k) {
                return Some(img);
            }
            let v = self.cpus.iter_mut().find(|v| v.held_fp == k || v.saving == k)?;
            if v.saving == k {
                // On their way out: the run began a moment ago.
                let done = unsafe { v.swap?.1 .0.add(SAVED_FP) };
                while v.flight.is_some() && unsafe { std::ptr::read_volatile(done) } == 0 {
                    if matches!(&v.worker, Some(w) if w.slot.state.load(Ordering::Acquire) == DONE) {
                        break; // (it failed)
                    }
                    std::hint::spin_loop();
                }
                return v.saved_fp().map(|x| x.1);
            }
            // Still in a processor that isn't running.
            v.held_fp = 0;
            let mut c = Cpu::default();
            v.read_fp(&mut c);
            Some(fx_image(&c))
        }
    }

    impl Vcpu {
        /// Take the vector registers that the run's start set aside, if any.
        fn saved_fp(&mut self) -> Option<(u64, Box<[u8; 512]>)> {
            let k = std::mem::take(&mut self.saving);
            (k != 0).then(|| {
                let mut img = Box::new([0u8; 512]);
                // SAFETY: the data frame is 4 KiB, and the switch is done with it.
                unsafe { std::ptr::copy_nonoverlapping(self.swap.unwrap().1 .0.add(OUT), img.as_mut_ptr(), 512) };
                (k, img)
            })
        }

        /// Read the vector registers of a processor that isn't running.
        fn read_fp(&mut self, cpu: &mut Cpu) {
            let mut names: Vec<u32> = (0..16).map(|i| XMM0 + i).collect();
            names.push(MXCSR_REG);
            let v = self.runner.vm.get(&names).expect("reading the vector registers");
            for i in 0..16 {
                let x = v[i].0;
                cpu.vr[i] = x[0] as u128 | (x[1] as u128) << 64;
            }
            cpu.fpcr = v[16].0[1] & 0xffff_ffff;
            if let Some(h) = self.held.as_mut() {
                h[FP_AT..FP_AT + 17].copy_from_slice(&v.iter().zip(&names).map(|(v, n)| (*n, *v)).collect::<Vec<_>>());
            }
        }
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

    /// Whether new memory is entered in the hypervisor's page tables at
    /// once: else the guest's first touch of each page costs about 14 us,
    /// against half a microsecond (`hf hv` measures it). `HF_POPULATE=0`: no.
    fn populate() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("HF_POPULATE").map_or(true, |v| v != "0"))
    }

    fn engine() -> Result<Engine, String> {
        let n = super::cpus();
        let vm = Vm::with_processors(n as u32)?;
        // Map every frame chunk, now and from now on.
        let part = vm.mapper();
        for (p, gpa, size) in crate::frames::watch(Box::new(move |p, gpa, size| {
            let _ = unsafe { part.map(p, gpa, size as u64) };
            if populate() {
                part.populate(gpa, size as u64);
            }
        })) {
            unsafe { vm.map(p, gpa, size as u64, crate::whp::MAP_R | crate::whp::MAP_W | crate::whp::MAP_X)? };
        }
        if !vm.start_time() && n > 1 {
            return Err("this Windows can't run several processors (HF_CPUS=1 works)".into());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let mut cpus = Vec::new();
        for i in 0..n {
            let v = vcpu(&vm, i, &stop, cpus.first().map(|v: &Vcpu| v.tsc_offset))?;
            cpus.push(v);
        }
        Ok(Engine { _vm: vm, cpus, stop, tick: tick(), parked: Default::default(), next_park: 0 })
    }

    /// The guest's counter, read between two reads of the host's: the
    /// offset is taken from the earlier one, so a time computed in the
    /// guest is never ahead of the host's.
    fn tsc_offset(vm: &Vm) -> Result<u64, String> {
        let mut best = (u64::MAX, 0);
        for _ in 0..20 {
            let a = tsc();
            let g = vm.get(&[TSC_REG])?[0].0[0];
            best = best.min((tsc() - a, g.wrapping_sub(a)));
        }
        Ok(best.1)
    }

    const TSC_REG: u32 = 0x2000; // WHvX64RegisterTsc
    const TSC_AUX: u32 = 0x207b; // WHvX64RegisterTscAux: what `rdtscp` gives

    /// Set up processor `i`; `first` is the first one's counter offset.
    fn vcpu(vm: &Vm, i: usize, stop: &Arc<AtomicBool>, first: Option<u64>) -> Result<Vcpu, String> {
        let vm = vm.processor(i as u32);
        let (_, sys) = crate::frames::alloc(true);
        vm.setup_long_mode(0, sys)?;
        let running = Arc::new(AtomicU64::new(0));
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
        // (Setting a processor's counter is off by tens of microseconds:
        // programs are told how far each is ahead instead.)
        let offset = tsc_offset(&vm)?;
        vm.set(&[(TSC_AUX, Value::u64(i as u64))])?;
        crate::vdso::processor(i, offset.wrapping_sub(first.unwrap_or(offset)));
        let va = SWAP + i as u64 * 0x2000;
        let swap = (std::env::var("HF_FXSWAP").as_deref() != Ok("0")).then(|| {
            let (code, data) = (crate::frames::alloc(true), crate::frames::alloc(true));
            let (c, g) = (swap_code(va + 0x1000), gdt());
            // SAFETY: fresh frames of 4 KiB.
            unsafe {
                std::ptr::copy_nonoverlapping(c.as_ptr(), code.0, c.len());
                std::ptr::copy_nonoverlapping(g.as_ptr(), data.0.add(GDT) as *mut u64, g.len());
            }
            (code, data)
        });
        if swap.is_some() {
            vm.set(&[(reg::GDTR, Value::table(va + 0x1000 + GDT as u64, 0x4f))])?;
        }
        let runner = |vm: Vm| Runner { vm, swap_va: if swap.is_some() { va } else { 0 }, running: running.clone(), epoch, slice_ns: slice_ns.clone() };
        let worker = (super::cpus() > 1).then(|| {
            let job = Job { regs: [(0, Value::default()); REGS + 2], n: 0 };
            let done = Done { exit: Ok(VmExit::Canceled), rip: 0, regs: None, ran: 0 };
            let slot = Arc::new(Slot { state: Default::default(), job: job.into(), done: done.into() });
            let (r, s, stop) = (runner(vm.processor(i as u32)), slot.clone(), stop.clone());
            let t = std::thread::Builder::new().name(format!("cpu {i}")).spawn(move || work(&s, &r, &stop)).expect("a thread");
            Worker { slot, thread: t.thread().clone() }
        });
        Ok(Vcpu { runner: runner(vm), held: None, tlb: 0, space: Default::default(), tsc_offset: offset, swap, held_fp: 0, saving: 0, worker, flight: None, ran: 0 })
    }

    impl Drop for Engine {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if super::stats::on() {
                let now: Vec<_> = self.cpus.iter().map(|v| tsc_offset(&v.runner.vm).map_or(0, |o| o.wrapping_sub(v.tsc_offset) as i64)).collect();
                eprintln!("[hv] the processors' counters moved by {now:?} ticks");
            }
            // The partition goes after the runs in it.
            for v in &self.cpus {
                if let Some(w) = v.worker.as_ref().filter(|_| v.flight.is_some()) {
                    while w.slot.state.load(Ordering::Acquire) == GO {
                        v.runner.vm.canceler().cancel();
                        std::thread::yield_now();
                    }
                }
            }
        }
    }

    /// The registers of `cpu` that differ from what processor `i` holds,
    /// which will hold them. Its TLB is flushed if page table entries were
    /// cleared or downgraded since it last was.
    fn prepare(e: &mut Engine, i: usize, m: &mut Machine) -> Result<Job, String> {
        let (cr3, generation, alive) = {
            let mut g = m.mem.gpt.borrow_mut();
            let g = g.get_or_insert_with(crate::gpt::Gpt::new);
            if let Some((code, data)) = e.cpus[i].swap {
                // (Entries may have been cleared or made read-only.)
                use crate::gpt::{NX, P, W};
                let va = SWAP + i as u64 * 0x2000;
                for (va, leaf) in [(va, code.1 | P), (va + 0x1000, data.1 | P | W | NX)] {
                    if g.get(va) != leaf {
                        g.set(va, leaf);
                    }
                }
            }
            (g.cr3(), g.settle(), std::rc::Rc::downgrade(&g.alive))
        };
        let cpu = &mut m.cpu;
        if cpu.fp_in_vm && cpu.vcpu as usize != i {
            // (On another processor, not parked: through `cpu`.)
            let mut c = std::mem::take(cpu);
            e.cpus[c.vcpu as usize].read_fp(&mut c);
            c.fp_in_vm = false;
            *cpu = c;
        }
        let img = match cpu.fp_parked {
            _ if cpu.fp_in_vm => None,
            0 => Some(fx_image(cpu)),
            k if k == e.cpus[i].held_fp => None,
            k => Some(e.take_park(k).unwrap_or_else(|| {
                eprintln!("[hv] lost the vector registers of park {k}");
                fx_image(cpu)
            })),
        };
        let v = &mut e.cpus[i];
        let mut regs = image(cpu, cr3);
        // Where the run starts in the switch's code, if it does.
        let mut start = None;
        if let Some((_, data)) = v.swap {
            match img {
                Some(img) => {
                    // SAFETY: the data frame is 4 KiB and only HyperFluid's.
                    unsafe {
                        std::ptr::copy_nonoverlapping(img.as_ptr(), data.0.add(IN), 512);
                        std::ptr::write_volatile(data.0.add(SAVED_FP), 0);
                    }
                    start = Some(if v.held_fp != 0 { 0 } else { LOAD_ONLY });
                    v.saving = std::mem::take(&mut v.held_fp);
                }
                None if !cpu.fp_in_vm => v.held_fp = 0, // (still in the processor)
                None => {}
            }
            cpu.fp_parked = 0;
            cpu.fp_in_vm = true;
            cpu.vcpu = i as u8;
        }
        if cpu.fp_in_vm {
            // The processor holds this thread's vector registers already.
            if let Some(h) = &v.held {
                regs[FP_AT..FP_AT + 17].copy_from_slice(&h[FP_AT..FP_AT + 17]);
            }
        }
        let flush = v.tlb != generation;
        let new_cr3 = flush || v.held.as_ref().is_none_or(|h| h[CR3_AT].1 != regs[CR3_AT].1);
        // (By the hypervisor if the old tables are gone.)
        let there = v.held.is_some() && v.space.strong_count() > 0;
        if new_cr3 && there && v.swap.is_some() {
            start = start.or(Some(NO_VECTORS));
        }
        let mut job = Job { regs: [(0, Value::default()); REGS + 2], n: 0 };
        let mut put = |r: (u32, Value)| {
            job.regs[job.n] = r;
            job.n += 1;
        };
        if let (Some(at), Some((_, data))) = (start, v.swap) {
            let (cs, ss) = (crate::whp::SEL_CODE3 as u64, crate::whp::SEL_DATA3 as u64);
            // CR3, rax, then what `iretq` takes: rip, cs, rflags, rsp, ss.
            let w = [cr3, cpu.x[0], cpu.pc, cs, rflags(cpu), cpu.x[RSP], ss];
            // SAFETY: as above.
            unsafe { std::ptr::copy_nonoverlapping(w.as_ptr(), data.0.add(NEW_CR3) as *mut u64, w.len()) };
            put((reg::RIP, Value::u64(v.runner.swap_va + at + if new_cr3 && there { 0 } else { WITHOUT_CR3 })));
            // (Any flags do but single step and NT, which `iretq` refuses.)
            let now = v.held.as_ref().map_or(0, |h| h[17].1 .0[0]);
            if now & 0x4100 != 0 || now == 0 {
                put((reg::RFLAGS, Value::u64(0x202)));
            }
            ring(0).into_iter().for_each(&mut put);
        }
        for (k, r) in regs.iter().enumerate() {
            let same = v.held.as_ref().is_some_and(|h| h[k].1 == r.1);
            // (The switch sets these itself.)
            let done = start.is_some() && (matches!(r.0, reg::RAX | reg::RSP | reg::RIP | reg::RFLAGS) || r.0 == reg::CR3 && there);
            if !done && (!same || r.0 == reg::CR3 && flush) {
                put(*r);
            }
        }
        v.held = Some(regs);
        v.tlb = generation;
        v.space = alive;
        Ok(job)
    }

    /// Where XMM0..15 and MXCSR are in [`image`].
    const FP_AT: usize = 20;
    const CR3_AT: usize = FP_AT + 17;
    const REGS: usize = CR3_AT + 1;
    /// The registers of [`image`].
    type Regs = [(u32, Value); REGS];
    /// Stands for a vector register's unknown value in `held`.
    const UNKNOWN: Value = Value([0xdead_beef_dead_beef, 0x5a5a_5a5a_5a5a_5a5a]);

    /// The flags of `cpu`: those programs may change, and IF, which stays
    /// set (as does the reserved bit).
    fn rflags(cpu: &Cpu) -> u64 {
        cpu.x[16] & 0x25_4dd5 | 0x202
    }

    /// The register values `cpu` stands for, in a fixed order.
    fn image(cpu: &Cpu, cr3: u64) -> Regs {
        let mut regs = [(0, Value::default()); REGS];
        for (k, &r) in GPRS.iter().enumerate() {
            let v = match k {
                16 => cpu.pc,
                17 => rflags(cpu),
                _ => cpu.x[k],
            };
            regs[k] = (r, Value::u64(v));
        }
        regs[18] = (FS_BASE_SEG, Value::segment(cpu.tpidr_el0, 0xffff_ffff, crate::whp::SEL_DATA3, crate::whp::ATTR_DATA3));
        regs[19] = (GS_BASE_SEG, Value::segment(cpu.x[17], 0xffff_ffff, crate::whp::SEL_DATA3, crate::whp::ATTR_DATA3));
        for i in 0..16 {
            let v = cpu.vr[i];
            regs[FP_AT + i] = (XMM0 + i as u32, Value([v as u64, (v >> 64) as u64]));
        }
        // XmmControlStatus: last data pointer, then MXCSR and its mask.
        let mxcsr = if cpu.fpcr == 0 { 0x1f80 } else { cpu.fpcr };
        regs[FP_AT + 16] = (MXCSR_REG, Value([0, mxcsr | 0xffff << 32]));
        regs[CR3_AT] = (reg::CR3, Value::u64(cr3));
        regs
    }

    /// Processor `v`'s registers `r` (of [`SAVED`]) into `cpu`, remembered as held.
    fn save(v: &mut Vcpu, r: &[Value; 20], cpu: &mut Cpu, cr3: u64) {
        for k in 0..16 {
            cpu.x[k] = r[k].0[0];
        }
        cpu.pc = r[16].0[0];
        cpu.x[16] = r[17].0[0];
        cpu.tpidr_el0 = r[18].0[0];
        cpu.x[17] = r[19].0[0];
        let mut h = image(cpu, cr3);
        for r in &mut h[FP_AT..FP_AT + 17] {
            r.1 = UNKNOWN;
        }
        v.held = Some(h);
        cpu.fp_in_vm = true;
        cpu.vcpu = v.runner.vm.index() as u8;
    }

    /// The registers read after a run.
    const SAVED: [u32; 20] = {
        let mut n = [FS_BASE_SEG; 20];
        let mut k = 0;
        while k < GPRS.len() {
            n[k] = GPRS[k];
            k += 1;
        }
        n[19] = GS_BASE_SEG;
        n
    };

    /// Fetch the vector registers left in the processor into `cpu`.
    pub fn sync_fp(cpu: &mut Cpu) {
        ENGINE.with(|e| {
            let mut e = e.borrow_mut();
            let Some(Ok(e)) = e.as_mut() else { return };
            let k = std::mem::take(&mut cpu.fp_parked);
            if k == 0 {
                e.cpus[cpu.vcpu as usize].read_fp(cpu);
                return;
            }
            match e.take_park(k) {
                Some(img) => fx_decode(&img, cpu),
                None => eprintln!("[hv] lost the vector registers of park {k}"),
            }
        });
        cpu.fp_in_vm = false;
    }

    /// Run `m` (an x86-64 machine) for about `budget` instructions' worth
    /// of time.
    pub fn run(m: &mut Machine, budget: u64) -> Result<Exit, Fault> {
        with(|e| {
            // (Where its vector registers are, if that is free.)
            let i = Some(m.cpu.vcpu as usize).filter(|&i| i < e.cpus.len() && e.cpus[i].flight.is_none());
            let i = i.unwrap_or_else(|| e.cpus.iter().position(|v| v.flight.is_none()).expect("a free processor"));
            let mut job = begin(e, i, m, budget)?;
            if e.cpus.len() == 1 {
                crate::vdso::enter(tsc().wrapping_add(e.cpus[0].tsc_offset), e.tick);
            }
            loop {
                let done = e.cpus[i].runner.exec(&job);
                match end(e, i, m, done) {
                    Next::Stop(r) => return r,
                    Next::Again(j) => job = j,
                }
            }
        })
    }

    fn with<T>(f: impl FnOnce(&mut Engine) -> T) -> T {
        ENGINE.with(|e| match e.borrow_mut().get_or_insert_with(engine) {
            Ok(e) => f(e),
            Err(msg) => panic!("x86-64 programs need the hypervisor: {msg}"),
        })
    }

    fn fail(msg: String) -> Fault {
        eprintln!("[hv] {msg}");
        Fault::Undefined { pc: 0, insn: 0 }
    }

    /// Give processor `i` to `m`'s thread.
    fn begin(e: &mut Engine, i: usize, m: &mut Machine, budget: u64) -> Result<Job, Fault> {
        let t = super::stats::on().then(std::time::Instant::now);
        let job = prepare(e, i, m).map_err(fail)?;
        let slice = budget.saturating_mul(crate::linux::NS_PER_INSN).clamp(1_000_000, 20_000_000);
        e.cpus[i].runner.slice_ns.store(slice, Ordering::Relaxed);
        e.cpus[i].ran = 0;
        if let Some(t) = t {
            super::stats::add(&super::stats::RUNS, 1);
            super::stats::add(&super::stats::LOAD_NS, t.elapsed().as_nanos() as u64);
        }
        Ok(job)
    }

    enum Next {
        Stop(Result<Exit, Fault>),
        /// A page fault seen to: the guest goes on.
        Again(Job),
    }

    /// See to what the guest stopped for on processor `i`.
    fn end(e: &mut Engine, i: usize, m: &mut Machine, done: Done) -> Next {
        let st = super::stats::on();
        let (v, tick) = (&mut e.cpus[i], e.tick);
        v.ran += done.ran;
        if let Some((k, img)) = v.saved_fp() {
            e.parked.insert(k, img);
        }
        let exit = match done.exit {
            Ok(x) => x,
            Err(msg) => {
                v.held = None;
                return Next::Stop(Err(fail(msg)));
            }
        };
        let cr3 = m.mem.gpt.borrow().as_ref().map_or(0, |g| g.cr3());
        let ran = v.ran;
        // (Rounded up: the clock must not fall behind what the guest read.)
        let account = |m: &mut Machine| m.retired += (((ran as u128 * tick as u128) >> 32) as u64).div_ceil(crate::linux::NS_PER_INSN).max(1);
        if v.runner.in_swap(done.rip) {
            // `iretq` refused where to go on (`cpu` has it still).
            let mut r = image(&m.cpu, cr3);
            r[16].1 = Value::u64(0);
            let set: Vec<_> = r[..20].iter().copied().chain(ring(3)).collect();
            if let Err(msg) = v.runner.vm.set(&set) {
                return Next::Stop(Err(fail(msg)));
            }
            r[FP_AT..FP_AT + 17].iter_mut().for_each(|v| v.1 = UNKNOWN);
            v.held = Some(r);
            account(m);
            return Next::Stop(Err(match exit {
                VmExit::Exception { vector: 12 | 13, .. } => Fault::Unmapped { addr: 0, pc: m.cpu.pc },
                _ => fail(format!("{exit:?} in the vector register switch")),
            }));
        }
        if let VmExit::Exception { vector: PF, error, param, .. } = exit {
            // Error code: bit 1 write, bit 4 instruction fetch.
            let tp = std::time::Instant::now();
            let ok = m.mem.guest_fault(param, error & 2 != 0, error & 16 != 0);
            if st {
                super::stats::add(&super::stats::PF, 1);
                super::stats::add(&super::stats::PF_NS, tp.elapsed().as_nanos() as u64);
            }
            if ok {
                let mut job = Job { regs: [(0, Value::default()); REGS + 2], n: 0 };
                let mut g = m.mem.gpt.borrow_mut();
                let g = g.as_mut().unwrap();
                if g.stale || v.tlb != g.generation {
                    if st {
                        super::stats::add(&super::stats::CR3, 1);
                    }
                    job.regs[0] = (reg::CR3, Value::u64(cr3));
                    job.n = 1;
                    v.tlb = g.settle();
                } else if super::cpus() > 1 {
                    // The fault made this processor forget the old entry;
                    // the others may still have it.
                    v.tlb = g.bump();
                }
                return Next::Again(job);
            }
        }
        let regs = match done.regs {
            Some(r) => r,
            None => match v.runner.saved() {
                Ok(r) => r,
                Err(msg) => return Next::Stop(Err(fail(msg))),
            },
        };
        save(v, &regs, &mut m.cpu, cr3);
        account(m);
        let rip = done.rip;
        Next::Stop(match exit {
            VmExit::Exception { vector: PF, param, .. } => Err(Fault::Unmapped { addr: param, pc: m.cpu.pc }),
            // (Rarely, the hypervisor hands over no instruction bytes:
            // then they are read from memory.)
            VmExit::Exception { vector: UD, ref bytes, .. } if bytes.starts_with(&[0x0f, 0x05]) || m.mem.read(rip, 1).is_ok_and(|w| w == 0x050f) => {
                if st {
                    super::stats::add(&super::stats::SVC, 1);
                }
                m.cpu.pc = rip + 2;
                Ok(Exit::Svc(0))
            }
            VmExit::Exception { vector, ref bytes, .. } => {
                let insn = bytes.iter().take(4).enumerate().fold(0u32, |a, (i, &b)| a | (b as u32) << (8 * i));
                Err(match vector {
                    // #GP and #SS: a bad address (non-canonical) or a privileged instruction.
                    13 | 12 => Fault::Unmapped { addr: 0, pc: rip },
                    _ => Fault::Undefined { pc: rip, insn },
                })
            }
            VmExit::Canceled => {
                if st {
                    super::stats::add(&super::stats::CANCEL, 1);
                }
                Ok(Exit::Limit)
            }
            VmExit::Memory { gpa, gva, .. } => Err(fail(format!("guest-physical {gpa:#x} (virtual {gva:#x}) is not mapped, at {rip:#x}"))),
            VmExit::Other { reason, .. } => Err(fail(format!("unexpected exit {reason:#x} at {rip:#x}"))),
        })
    }

    fn launch(v: &mut Vcpu, job: Job) {
        v.flight = Some(crate::frames::run_started());
        let w = v.worker.as_ref().expect("a worker");
        debug_assert_eq!(w.slot.state.load(Ordering::Relaxed), FREE);
        // SAFETY: `FREE`: the cells are this thread's.
        unsafe { *w.slot.job.get() = job };
        w.slot.state.store(GO, Ordering::Release);
        w.thread.unpark();
    }

    /// Run `m`'s thread on processor `i` (a free one), beside this thread,
    /// for about `budget`. Until [`complete`], `m.cpu` is out of date.
    pub fn start(i: usize, m: &mut Machine, budget: u64) -> Result<(), Fault> {
        with(|e| {
            let job = begin(e, i, m, budget)?;
            launch(&mut e.cpus[i], job);
            Ok(())
        })
    }

    /// A processor whose run has ended; `after`: look at those behind it
    /// first.
    pub fn finished(after: usize) -> Option<usize> {
        // (No engine, no runs: ARM programs do without the hypervisor.)
        ENGINE.with(|e| {
            let e = e.borrow();
            let Some(Ok(e)) = e.as_ref() else { return None };
            let n = e.cpus.len();
            (1..=n).map(|k| (after + k) % n).find(|&i| {
                let v = &e.cpus[i];
                v.flight.is_some() && v.worker.as_ref().is_some_and(|w| w.slot.state.load(Ordering::Acquire) == DONE)
            })
        })
    }

    /// See to what the thread of `m` stopped for on processor `i` (which has
    /// [`finished`]). `None`: only a page fault, it runs on already.
    pub fn complete(i: usize, m: &mut Machine) -> Option<Result<Exit, Fault>> {
        with(|e| {
            let v = &mut e.cpus[i];
            let slot = &v.worker.as_ref().expect("a worker").slot;
            // SAFETY: `DONE`: the cells are this thread's.
            let done = unsafe { std::mem::replace(&mut *slot.done.get(), Done { exit: Ok(VmExit::Canceled), rip: 0, regs: None, ran: 0 }) };
            slot.state.store(FREE, Ordering::Release);
            crate::frames::run_ended(v.flight.take().expect("a run"));
            match end(e, i, m, done) {
                Next::Stop(r) => Some(r),
                Next::Again(job) => {
                    call_back(e, m);
                    launch(&mut e.cpus[i], job);
                    None
                }
            }
        })
    }

    impl Vcpu {
        /// Make the run here, if there is one, end now.
        fn stop(&self) {
            let Some(w) = self.worker.as_ref().filter(|_| self.flight.is_some()) else { return };
            while w.slot.state.load(Ordering::Acquire) != DONE {
                self.runner.vm.canceler().cancel();
                for _ in 0..500 {
                    if w.slot.state.load(Ordering::Acquire) == DONE {
                        break;
                    }
                    std::hint::spin_loop();
                }
            }
        }
    }

    /// Make the run on processor `i` end now.
    pub fn recall(i: usize) {
        with(|e| e.cpus[i].stop())
    }

    /// Stop the other threads of `m`'s program whose processors may still
    /// use pages it had before something changed.
    fn call_back(e: &Engine, m: &Machine) {
        let g = m.mem.gpt.borrow();
        let Some(g) = g.as_ref() else { return };
        let its = |v: &&Vcpu| v.flight.is_some() && v.tlb < g.down && v.held.as_ref().is_some_and(|h| h[CR3_AT].1 == Value::u64(g.cr3()));
        for v in e.cpus.iter().filter(its) {
            if super::stats::on() {
                super::stats::add_op("processor", "call back", 0);
            }
            v.stop();
        }
    }

    /// After something was done for a thread of `m`: no other thread of the
    /// program may go on with pages that are no longer its.
    pub fn sync(m: &Machine) {
        let down = m.mem.gpt.borrow_mut().as_mut().is_some_and(|g| {
            let was = g.down;
            g.settle();
            g.down != was
        });
        if down {
            with(|e| call_back(e, m))
        }
    }

    /// A free processor for `cpu`'s thread: the one that has its vector
    /// registers, or one that has nobody's.
    pub fn free(cpu: &Cpu) -> Option<usize> {
        with(|e| {
            let free = |v: &&Vcpu| v.flight.is_none();
            let at = |v: Option<&Vcpu>| v.map(|v| v.runner.vm.index() as usize);
            at(e.cpus.iter().filter(free).find(|v| cpu.fp_parked != 0 && v.held_fp == cpu.fp_parked || cpu.fp_in_vm && cpu.vcpu as u32 == v.runner.vm.index()))
                .or_else(|| at(e.cpus.iter().filter(free).find(|v| v.held_fp == 0)))
                .or_else(|| at(e.cpus.iter().find(free)))
        })
    }

    /// Is any run going on (or ended and not completed)?
    pub fn flying() -> usize {
        ENGINE.with(|e| e.borrow().as_ref().map_or(0, |e| e.as_ref().map_or(0, |e| e.cpus.iter().filter(|v| v.flight.is_some()).count())))
    }

    /// Wait until a run has ended, for `ns` at most, or until the window or
    /// the network has something.
    pub fn wait(ns: u64) {
        let t = std::time::Instant::now();
        let mut n = 0u32;
        loop {
            if finished(0).is_some() {
                return;
            }
            let e = t.elapsed().as_nanos() as u64;
            if e >= ns {
                return;
            }
            if e > 40_000 && ns - e >= 1_000_000 {
                break;
            }
            n += 1;
            if n % 64 == 0 && e > 40_000 {
                std::thread::yield_now();
            }
            std::hint::spin_loop();
        }
        ASLEEP.store(true, Ordering::SeqCst);
        if finished(0).is_none() {
            crate::hostgl::wait(ns - t.elapsed().as_nanos().min(ns as u128) as u64);
        }
        ASLEEP.store(false, Ordering::SeqCst);
    }

    thread_local! {
        /// With several processors the guest's clock goes with the host's
        /// counter: the counter and the clock at one moment.
        static ANCHOR: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
    }

    /// The guest's clock is `mono` now. (Only while nothing runs: programs
    /// read the clock at any time.)
    pub fn set_clock(mono: u64, wall: u64) {
        ANCHOR.set((tsc(), mono));
        if ENGINE.with(|e| e.borrow().is_some()) {
            show_clock(wall);
        }
    }

    /// Tell programs how to compute the time.
    pub fn show_clock(wall: u64) {
        with(|e| {
            // (From now on: the processors' counters may have begun after
            // the moment kept so far.)
            let t = tsc();
            let (t0, mono) = ANCHOR.get();
            let mono = mono + ((t.saturating_sub(t0) as u128 * e.tick as u128) >> 32) as u64;
            ANCHOR.set((t, mono));
            crate::vdso::set_now(mono, wall);
            crate::vdso::enter(t.wrapping_add(e.cpus[0].tsc_offset), e.tick);
        })
    }

    /// The guest's clock (see [`set_clock`]).
    pub fn clock() -> u64 {
        let (t, mono) = ANCHOR.get();
        mono + ((tsc().saturating_sub(t) as u128 * tick() as u128) >> 32) as u64
    }
}

#[cfg(windows)]
pub use imp::{clock, complete, done_event, finished, flying, free, park_fp, recall, run, set_clock, show_clock, start, sync, sync_fp, wait, wake};

/// How many virtual processors programs run on (`HF_CPUS`, 1 to 8).
pub fn cpus() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        // (Moving threads between processors needs the switch.)
        let one = !cfg!(windows) || std::env::var("HF_FXSWAP").as_deref() == Ok("0");
        let n = std::env::var("HF_CPUS").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
        // (One of the host's is for HyperFluid itself.)
        let host = std::thread::available_parallelism().map_or(1, |n| n.get());
        if one { 1 } else { n.clamp(1, 8).min(host.max(2) - 1) }
    })
}

#[cfg(not(windows))]
mod none {
    use super::*;
    pub fn start(_: usize, _: &mut Machine, _: u64) -> Result<(), Fault> {
        unreachable!()
    }
    pub fn complete(_: usize, _: &mut Machine) -> Option<Result<Exit, Fault>> {
        None
    }
    pub fn finished(_: usize) -> Option<usize> {
        None
    }
    pub fn free(_: &Cpu) -> Option<usize> {
        None
    }
    pub fn flying() -> usize {
        0
    }
    pub fn recall(_: usize) {}
    pub fn wait(_: u64) {}
    pub fn sync(_: &Machine) {}
    pub fn set_clock(_: u64, _: u64) {}
    pub fn show_clock(_: u64) {}
    pub fn clock() -> u64 {
        0
    }
}
#[cfg(not(windows))]
pub use none::*;

#[cfg(not(windows))]
pub fn sync_fp(_: &mut crate::machine::Cpu) {}

#[cfg(not(windows))]
pub fn park_fp(_: &mut crate::machine::Cpu) {}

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

    /// Times a host file operation on guest path `path`, by what it does and
    /// where the file is, until dropped.
    pub struct FileOp(Option<(std::time::Instant, &'static str, &'static str)>);

    pub fn file_op(what: &'static str, path: &str) -> FileOp {
        FileOp(on().then(|| {
            let place = if crate::vfs::read_only_fs(path) {
                "image"
            } else if path.starts_with("/data/") {
                "data"
            } else if path.starts_with("/sys/fs/cgroup") {
                "cgroup"
            } else {
                "other"
            };
            (std::time::Instant::now(), what, place)
        }))
    }

    impl Drop for FileOp {
        fn drop(&mut self) {
            if let Some((t, what, place)) = self.0 {
                add_op(what, place, t.elapsed().as_nanos() as u64);
            }
        }
    }

    /// Host file operations: (what, where) -> (count, ns).
    pub static OPS: Mutex<Vec<(&'static str, &'static str, u64, u64)>> = Mutex::new(Vec::new());

    pub fn add_op(what: &'static str, place: &'static str, ns: u64) {
        let mut v = OPS.lock().unwrap();
        match v.iter_mut().find(|x| x.0 == what && x.1 == place) {
            Some(x) => {
                x.2 += 1;
                x.3 += ns;
            }
            None => v.push((what, place, 1, ns)),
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
        s += "\n[hv] host files and graphics (count, ms):";
        let mut ops = OPS.lock().unwrap().clone();
        ops.sort_by_key(|x| std::cmp::Reverse(x.3));
        for (what, place, n, ns) in ops.iter().take(40) {
            s += &format!(" {what}-{place}:{n},{:.0}", *ns as f64 / 1e6);
        }
        s += "\n";
        s
    }
}
