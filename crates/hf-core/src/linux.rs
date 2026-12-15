//! Linux/AArch64 user-mode process emulation.
//!
//! Android apps are Linux processes, so emulating the syscall ABI (number in
//! X8, args in X0..X5, result in X0) lets HyperFluid run Android user-space
//! code directly, without emulating a kernel or devices.
//!
//! Threads (`clone` with `CLONE_VM`) share the address space and run one at a
//! time under a deterministic round-robin scheduler: a thread switches after
//! a fixed instruction slice or when it blocks (futex wait, yield, exit).
//! Runs are therefore reproducible.
//!
//! Processes (`fork`, `execve`, `wait4`) each get their own memory and file
//! table and are scheduled the same way. The running process's state lives in
//! [`Process`] itself; the others are parked and swapped in when they run.
//! A syscall that must wait (an empty pipe, a child still running) blocks its
//! thread and is re-executed once it can make progress.
//!
//! Guest address-space layout (one flat RAM region):
//!
//! ```text
//! RAM_BASE ... image ... brk heap -> ......... <- mmap area (dynamic linker, libraries) | stack | RAM top
//! ```

use std::io::Write;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::elf::{self, LoadedElf};
use crate::machine::{Cpu, Exit, Fault, Machine};
use crate::memory::Memory;
use crate::signal::*;
use crate::vfs::{errno::*, PipeWait, Vfs, WriteTo, AT_FDCWD, O_CLOEXEC};

/// First guest address; everything below faults (catches NULL dereferences).
pub const RAM_BASE: u64 = 0x1_0000;
pub const DEFAULT_RAM: usize = 256 << 20;
pub const STACK_SIZE: u64 = 8 << 20;
/// Space reserved for `brk` growth.
pub const BRK_MAX: u64 = 64 << 20;
const PAGE: u64 = 4096;
/// Instructions a thread runs before the scheduler switches to the next one.
pub const SLICE: u64 = 20_000;

mod nr {
    pub const GETCWD: u64 = 17;
    pub const DUP: u64 = 23;
    pub const DUP3: u64 = 24;
    pub const FCNTL: u64 = 25;
    pub const PIPE2: u64 = 59;
    pub const PSELECT6: u64 = 72;
    pub const PPOLL: u64 = 73;
    pub const IOCTL: u64 = 29;
    pub const MKDIRAT: u64 = 34;
    pub const UNLINKAT: u64 = 35;
    pub const SYMLINKAT: u64 = 36;
    pub const LINKAT: u64 = 37;
    pub const RENAMEAT: u64 = 38;
    pub const FTRUNCATE: u64 = 46;
    pub const FACCESSAT: u64 = 48;
    pub const CHDIR: u64 = 49;
    pub const OPENAT: u64 = 56;
    pub const CLOSE: u64 = 57;
    pub const GETDENTS64: u64 = 61;
    pub const LSEEK: u64 = 62;
    pub const READ: u64 = 63;
    pub const WRITE: u64 = 64;
    pub const READV: u64 = 65;
    pub const WRITEV: u64 = 66;
    pub const PREAD64: u64 = 67;
    pub const PWRITE64: u64 = 68;
    pub const READLINKAT: u64 = 78;
    pub const NEWFSTATAT: u64 = 79;
    pub const FSTAT: u64 = 80;
    pub const FSYNC: u64 = 82;
    pub const EXIT: u64 = 93;
    pub const EXIT_GROUP: u64 = 94;
    pub const SET_TID_ADDRESS: u64 = 96;
    pub const FUTEX: u64 = 98;
    pub const SET_ROBUST_LIST: u64 = 99;
    pub const NANOSLEEP: u64 = 101;
    pub const CLOCK_GETTIME: u64 = 113;
    pub const CLOCK_NANOSLEEP: u64 = 115;
    pub const SCHED_GETAFFINITY: u64 = 123;
    pub const SCHED_YIELD: u64 = 124;
    pub const KILL: u64 = 129;
    pub const TKILL: u64 = 130;
    pub const TGKILL: u64 = 131;
    pub const SIGALTSTACK: u64 = 132;
    pub const RT_SIGACTION: u64 = 134;
    pub const RT_SIGSUSPEND: u64 = 133;
    pub const RT_SIGPROCMASK: u64 = 135;
    pub const RT_SIGPENDING: u64 = 136;
    pub const RT_SIGRETURN: u64 = 139;
    pub const SETPGID: u64 = 154;
    pub const GETPGID: u64 = 155;
    pub const GETSID: u64 = 156;
    pub const SETSID: u64 = 157;
    pub const UNAME: u64 = 160;
    pub const GETRLIMIT: u64 = 163;
    pub const UMASK: u64 = 166;
    pub const PRCTL: u64 = 167;
    pub const GETPID: u64 = 172;
    pub const GETPPID: u64 = 173;
    pub const GETUID: u64 = 174;
    pub const GETEUID: u64 = 175;
    pub const GETGID: u64 = 176;
    pub const GETEGID: u64 = 177;
    pub const GETTID: u64 = 178;
    pub const SYSINFO: u64 = 179;
    pub const BRK: u64 = 214;
    pub const MUNMAP: u64 = 215;
    pub const CLONE: u64 = 220;
    pub const EXECVE: u64 = 221;
    pub const MMAP: u64 = 222;
    pub const MPROTECT: u64 = 226;
    pub const MADVISE: u64 = 233;
    pub const WAIT4: u64 = 260;
    pub const PRLIMIT64: u64 = 261;
    pub const RENAMEAT2: u64 = 276;
    pub const GETRANDOM: u64 = 278;
    pub const MEMBARRIER: u64 = 283;
    pub const STATX: u64 = 291;
    pub const RSEQ: u64 = 293;
    pub const FACCESSAT2: u64 = 439;
}

mod auxv {
    pub const AT_NULL: u64 = 0;
    pub const AT_PHDR: u64 = 3;
    pub const AT_PHENT: u64 = 4;
    pub const AT_PHNUM: u64 = 5;
    pub const AT_PAGESZ: u64 = 6;
    pub const AT_BASE: u64 = 7;
    pub const AT_ENTRY: u64 = 9;
    pub const AT_UID: u64 = 11;
    pub const AT_EUID: u64 = 12;
    pub const AT_GID: u64 = 13;
    pub const AT_EGID: u64 = 14;
    pub const AT_PLATFORM: u64 = 15;
    pub const AT_HWCAP: u64 = 16;
    pub const AT_CLKTCK: u64 = 17;
    pub const AT_SECURE: u64 = 23;
    pub const AT_RANDOM: u64 = 25;
    pub const AT_EXECFN: u64 = 31;
    pub const HWCAP_FP: u64 = 1 << 0;
    pub const HWCAP_ASIMD: u64 = 1 << 1;
}

mod clone_flags {
    pub const CLONE_VM: u64 = 0x100;
    pub const CLONE_SETTLS: u64 = 0x80000;
    pub const CLONE_PARENT_SETTID: u64 = 0x100000;
    pub const CLONE_CHILD_CLEARTID: u64 = 0x200000;
    pub const CLONE_VFORK: u64 = 0x4000;
    pub const CLONE_CHILD_SETTID: u64 = 0x1000000;
}

const PID: u64 = 1000;
const EINTR: i64 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The guest called `exit_group` (or its last thread exited) with this status.
    Exited(i32),
    /// The guest was killed by this signal (`abort()` raises SIGABRT, 6).
    Signaled(i32),
    /// Every thread is blocked (futex, pipe, wait) and nothing can wake it.
    Deadlock,
    /// The guest stopped on BRK/HLT, or the instruction budget ran out.
    Stopped(Exit),
}

/// How a process ended.
#[derive(Clone, Copy)]
enum Term {
    Code(i32),
    Sig(i32),
}

impl Term {
    /// The status word `wait4` reports.
    fn wait_status(self) -> u32 {
        match self {
            Term::Code(c) => ((c & 0xff) as u32) << 8,
            Term::Sig(s) => (s & 0x7f) as u32,
        }
    }
}

/// Why a thread waits; the syscall is re-executed once this is ready.
#[derive(Clone)]
enum Block {
    Pipe(PipeWait),
    /// `wait4` for a child: pid, or -1 for any.
    Child(i64),
    /// `rt_sigsuspend`: any caught signal.
    Signal,
    /// `ppoll`/`pselect6`: any of these pipes; `timed` = finite timeout.
    Poll { waits: Vec<PipeWait>, timed: bool },
}

#[derive(Clone)]
enum TState {
    Runnable,
    Futex { addr: u64, bitset: u32, timed: bool },
    Blocked(Block),
    Dead,
}

impl TState {
    fn runnable(&self) -> bool {
        matches!(self, TState::Runnable)
    }
}

struct Thread {
    tid: u64,
    /// Saved registers. Stale for the running thread (its live state is `m.cpu`).
    cpu: Cpu,
    clear_tid: u64,
    state: TState,
    /// Blocked signals.
    mask: u64,
    /// Signals sent to this thread, waiting for delivery.
    pending: u64,
    alt: AltStack,
    /// The mask `rt_sigsuspend` replaced, reinstated by the handler's return.
    saved_mask: Option<u64>,
    /// A timed poll ran out of time: its rerun returns 0.
    timed_out: bool,
}

impl Thread {
    fn new(tid: u64, cpu: Cpu, clear_tid: u64, mask: u64) -> Self {
        Self { tid, cpu, clear_tid, state: TState::Runnable, mask, pending: 0, alt: AltStack::default(), saved_mask: None, timed_out: false }
    }
}

/// The first unblocked signal with a handler that is waiting for `th`.
fn deliverable(th: &Thread, sigpend: u64, sigact: &[SigAct; 65]) -> Option<usize> {
    let mut pend = (th.pending | sigpend) & !th.mask;
    while pend != 0 {
        let sig = pend.trailing_zeros() as usize + 1;
        if sigact[sig].caught() {
            return Some(sig);
        }
        pend &= pend - 1;
    }
    None
}

/// What a syscall asks the scheduler to do.
enum Flow {
    Ret(i64),
    /// Return the value, then let another thread run.
    Yield(i64),
    /// The current thread is blocked or dead: pick another one.
    Switch,
    Exit(i32),
    Signal(i32),
    /// Registers already hold the result (execve replaced them).
    Keep,
}

/// A process that is not running right now (or a zombie awaiting `wait4`).
/// Mirrors the per-process fields of [`Process`].
struct Parked {
    pid: u64,
    ppid: u64,
    m: Machine,
    vfs: Vfs,
    threads: Vec<Thread>,
    cur: usize,
    brk_start: u64,
    brk: u64,
    mmap_top: u64,
    mmap_floor: u64,
    exe: String,
    last_exit: i32,
    sigact: [SigAct; 65],
    sigpend: u64,
    ended: Option<Term>,
}

/// The guest: the running Linux process (its fields here) plus any other
/// processes it created (parked).
pub struct Process {
    // ---- the running process
    pub m: Machine,
    pub vfs: Vfs,
    threads: Vec<Thread>,
    cur: usize,
    pid: u64,
    ppid: u64,
    brk_start: u64,
    brk: u64,
    /// Next free address below which `mmap` allocates (grows down).
    mmap_top: u64,
    mmap_floor: u64,
    exe: String,
    last_exit: i32,
    /// Signal actions, as set by `rt_sigaction`.
    sigact: [SigAct; 65],
    /// Signals sent to the process (any thread may take them).
    sigpend: u64,
    ended: Option<Term>,
    // ---- shared
    procs: Vec<Parked>,
    next_tid: u64,
    rng: u64,
    started: Instant,
    /// Instructions retired by processes no longer swapped in.
    retired_other: u64,
    /// Print every syscall to stderr.
    pub trace: bool,
}

fn page_up(v: u64) -> u64 {
    (v + PAGE - 1) & !(PAGE - 1)
}

impl Process {
    fn with_layout(m: Machine, image_end: u64, root: Option<PathBuf>) -> Self {
        let top = m.mem.base() + m.mem.len() as u64;
        let brk_start = page_up(image_end);
        let cpu = m.cpu.clone();
        Self {
            m,
            vfs: Vfs::new(root),
            threads: vec![Thread::new(PID, cpu, 0, 0)],
            cur: 0,
            pid: PID,
            ppid: 1,
            brk_start,
            brk: brk_start,
            mmap_top: top.saturating_sub(STACK_SIZE).max(brk_start) & !(PAGE - 1),
            mmap_floor: brk_start + BRK_MAX,
            exe: String::new(),
            last_exit: 0,
            sigact: [SigAct::default(); 65],
            sigpend: 0,
            ended: None,
            procs: Vec::new(),
            next_tid: PID + 1,
            rng: 0x9e37_79b9_7f4a_7c15,
            started: Instant::now(),
            retired_other: 0,
            trace: false,
        }
    }

    /// Guest instructions retired so far, over all processes.
    pub fn instructions(&self) -> u64 {
        self.retired_other + self.m.retired + self.procs.iter().map(|p| p.m.retired).sum::<u64>()
    }

    /// Exchange the running process with parked process `k`.
    fn swap_proc(&mut self, k: usize) {
        let p = &mut self.procs[k];
        std::mem::swap(&mut self.pid, &mut p.pid);
        std::mem::swap(&mut self.ppid, &mut p.ppid);
        std::mem::swap(&mut self.m, &mut p.m);
        std::mem::swap(&mut self.vfs, &mut p.vfs);
        std::mem::swap(&mut self.threads, &mut p.threads);
        std::mem::swap(&mut self.cur, &mut p.cur);
        std::mem::swap(&mut self.brk_start, &mut p.brk_start);
        std::mem::swap(&mut self.brk, &mut p.brk);
        std::mem::swap(&mut self.mmap_top, &mut p.mmap_top);
        std::mem::swap(&mut self.mmap_floor, &mut p.mmap_floor);
        std::mem::swap(&mut self.exe, &mut p.exe);
        std::mem::swap(&mut self.last_exit, &mut p.last_exit);
        std::mem::swap(&mut self.sigact, &mut p.sigact);
        std::mem::swap(&mut self.sigpend, &mut p.sigpend);
        std::mem::swap(&mut self.ended, &mut p.ended);
        // Another thread may have written the reserved address: drop the reservation.
        self.m.cpu.excl = None;
    }

    /// Wrap a machine that already has code loaded (raw images, tests).
    /// The heap starts right after `image_end`; SP is left as the caller set it.
    pub fn from_machine(m: Machine, image_end: u64) -> Self {
        Self::with_layout(m, image_end, None)
    }

    /// Load an AArch64 ELF executable and build its initial stack.
    ///
    /// `root` is the host directory used as the guest's `/`. A dynamically
    /// linked program's interpreter (e.g. `/system/bin/linker64`) is loaded
    /// from it; the interpreter then loads shared libraries itself.
    pub fn from_elf(data: &[u8], args: &[&str], env: &[&str], ram: usize, root: Option<PathBuf>) -> Result<Self, String> {
        let mut m = Machine::new(Memory::new(RAM_BASE, ram));
        let e = elf::load(&mut m, data)?;
        if e.end + BRK_MAX + STACK_SIZE > RAM_BASE + ram as u64 {
            return Err("not enough guest RAM for image, heap and stack".into());
        }
        let mut p = Self::with_layout(m, e.end, root);
        p.exe = args.first().map_or("/proc/self/exe".into(), |a| crate::vfs::normalize("/", a));
        let mut entry = e.entry;
        let mut interp_base = 0;
        if let Some(path) = &e.interp {
            let data = p.vfs.read_file(path).map_err(|_| match p.vfs.root() {
                Some(r) => format!("dynamically linked: interpreter {path} not found under {}", r.display()),
                None => format!("dynamically linked (needs {path}): pass a guest root directory that contains it"),
            })?;
            let (lo, hi) = elf::span(&data)?;
            let base = p.alloc_mmap(page_up(hi - lo)).ok_or("no room for the dynamic linker")?;
            let ie = elf::load_at(&mut p.m, &data, base - lo)?;
            interp_base = ie.bias;
            entry = ie.entry;
        }
        p.setup_stack(&e, interp_base, args, env).map_err(|a| format!("stack setup failed at {a:#x}"))?;
        p.m.cpu.pc = entry;
        Ok(p)
    }

    fn setup_stack(&mut self, e: &LoadedElf, interp_base: u64, args: &[&str], env: &[&str]) -> Result<(), u64> {
        let mut sp = self.m.mem.base() + self.m.mem.len() as u64;
        let mut push = |m: &mut Machine, bytes: &[u8]| -> Result<u64, u64> {
            sp -= bytes.len() as u64;
            m.load(sp, bytes)?;
            Ok(sp)
        };
        let mut cstr = |m: &mut Machine, s: &str| {
            let mut b = s.as_bytes().to_vec();
            b.push(0);
            push(m, &b)
        };
        let argv: Vec<u64> = args.iter().map(|a| cstr(&mut self.m, a)).collect::<Result<_, _>>()?;
        let envp: Vec<u64> = env.iter().map(|a| cstr(&mut self.m, a)).collect::<Result<_, _>>()?;
        let platform = cstr(&mut self.m, "aarch64")?;
        let random: [u8; 16] = std::array::from_fn(|_| self.next_random() as u8);
        let random_at = push(&mut self.m, &random)?;
        let execfn = argv.first().copied().unwrap_or(0);

        use auxv::*;
        let aux = [
            (AT_PHDR, e.phdr),
            (AT_PHENT, e.phent),
            (AT_PHNUM, e.phnum),
            (AT_PAGESZ, PAGE),
            (AT_BASE, interp_base),
            (AT_ENTRY, e.entry),
            (AT_UID, 0),
            (AT_EUID, 0),
            (AT_GID, 0),
            (AT_EGID, 0),
            (AT_PLATFORM, platform),
            (AT_HWCAP, HWCAP_FP | HWCAP_ASIMD),
            (AT_CLKTCK, 100),
            (AT_SECURE, 0),
            (AT_RANDOM, random_at),
            (AT_EXECFN, execfn),
            (AT_NULL, 0),
        ];
        let mut words = vec![args.len() as u64];
        words.extend(&argv);
        words.push(0);
        words.extend(&envp);
        words.push(0);
        for (k, v) in aux {
            words.extend([k, v]);
        }
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let sp = (sp - bytes.len() as u64) & !15;
        self.m.load(sp, &bytes)?;
        self.m.cpu.set_sp(sp);
        Ok(())
    }

    fn next_random(&mut self) -> u64 {
        // xorshift64*: deterministic, so guest runs are reproducible.
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        self.rng.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn zero(&mut self, addr: u64, len: u64) -> Result<(), u64> {
        self.m.load(addr, &vec![0; len as usize])
    }

    fn alloc_mmap(&mut self, len: u64) -> Option<u64> {
        if self.mmap_top < self.mmap_floor + len {
            return None;
        }
        self.mmap_top -= len;
        Some(self.mmap_top)
    }

    // ---------------------------------------------------------- guest memory helpers

    // Zero-length accesses always succeed, whatever the pointer (musl passes
    // `{NULL, 0}` iovecs, for example), as on Linux.
    fn read_bytes(&self, addr: u64, len: u64) -> Result<Vec<u8>, i64> {
        if len == 0 {
            return Ok(Vec::new());
        }
        self.m.mem.slice(addr, len as usize).map(|s| s.to_vec()).map_err(|_| EFAULT)
    }

    fn write_bytes(&mut self, addr: u64, data: &[u8]) -> Result<(), i64> {
        if data.is_empty() {
            return Ok(());
        }
        self.m.load(addr, data).map_err(|_| EFAULT)
    }

    fn read_cstr(&self, addr: u64) -> Result<String, i64> {
        let mut v = Vec::new();
        for i in 0..4096 {
            let b = self.m.mem.read(addr + i, 0).map_err(|_| EFAULT)? as u8;
            if b == 0 {
                return Ok(String::from_utf8_lossy(&v).into_owned());
            }
            v.push(b);
        }
        Err(EINVAL)
    }

    fn read_u32(&self, addr: u64) -> Result<u32, i64> {
        self.m.mem.read(addr, 2).map(|v| v as u32).map_err(|_| EFAULT)
    }

    // ---------------------------------------------------------- scheduling

    fn tid(&self) -> u64 {
        self.threads[self.cur].tid
    }

    /// Set a thread's syscall return value (in its live or saved registers).
    fn set_ret(&mut self, t: usize, v: i64) {
        if t == self.cur {
            self.m.cpu.x[0] = v as u64;
        } else {
            self.threads[t].cpu.x[0] = v as u64;
        }
    }

    fn switch_to(&mut self, j: usize) {
        if j == self.cur {
            return;
        }
        std::mem::swap(&mut self.m.cpu, &mut self.threads[self.cur].cpu);
        std::mem::swap(&mut self.m.cpu, &mut self.threads[j].cpu);
        self.cur = j;
        // Another thread may have written the reserved address: drop the reservation.
        self.m.cpu.excl = None;
    }

    /// Is a blocked syscall able to make progress now?
    fn block_ready(&self, waiter: u64, b: &Block) -> bool {
        match b {
            Block::Pipe(w) => w.ready(),
            Block::Signal => false,
            Block::Poll { waits, .. } => waits.iter().any(PipeWait::ready),
            Block::Child(want) => {
                let all = std::iter::once((self.pid, self.ppid, self.ended.is_some()))
                    .chain(self.procs.iter().map(|p| (p.pid, p.ppid, p.ended.is_some())));
                let mut any = false;
                for (pid, ppid, ended) in all {
                    if ppid == waiter && (*want < 0 || pid == *want as u64) {
                        if ended {
                            return true;
                        }
                        any = true;
                    }
                }
                !any // no such child left: wait4 now fails with ECHILD
            }
        }
    }

    /// Make every thread whose blocked syscall can now proceed runnable,
    /// stepping its PC back so the `svc` runs again.
    fn wake_ready(&mut self) {
        // None = the running process, Some(k) = parked process k.
        // `true` = rerun the syscall, `false` = it fails with EINTR.
        let mut ready = Vec::new();
        let all = std::iter::once((None, self.pid, &self.threads, self.sigpend, &self.sigact))
            .chain(self.procs.iter().enumerate().map(|(k, p)| (Some(k), p.pid, &p.threads, p.sigpend, &p.sigact)));
        for (k, pid, threads, sigpend, sigact) in all {
            for (t, th) in threads.iter().enumerate() {
                // A caught, unblocked signal interrupts any wait (SA_RESTART
                // reruns pipe/wait4 calls after the handler, as on Linux).
                let sig = deliverable(th, sigpend, sigact);
                let wake = match (&th.state, sig) {
                    (TState::Blocked(Block::Signal), Some(_)) | (TState::Futex { .. }, Some(_)) => Some(false),
                    (TState::Blocked(_), Some(s)) => Some(sigact[s].flags & SA_RESTART != 0),
                    (TState::Blocked(b), None) if self.block_ready(pid, b) => Some(true),
                    _ => None,
                };
                if let Some(rerun) = wake {
                    ready.push((k, t, rerun));
                }
            }
        }
        for (k, t, rerun) in ready {
            let (m, threads, cur) = match k {
                None => (&mut self.m, &mut self.threads, self.cur),
                Some(k) => {
                    let p = &mut self.procs[k];
                    (&mut p.m, &mut p.threads, p.cur)
                }
            };
            threads[t].state = TState::Runnable;
            let cpu = if t == cur { &mut m.cpu } else { &mut threads[t].cpu };
            if rerun {
                cpu.pc -= 4;
            } else {
                cpu.x[0] = -EINTR as u64;
            }
        }
    }

    /// Switch to the next runnable thread (round-robin over the running
    /// process's threads, then the other processes in pid order).
    /// Returns false if nothing can run.
    fn schedule(&mut self) -> bool {
        self.wake_ready();
        let n = self.threads.len();
        let here = |s: &Self, mut ks: std::ops::Range<usize>| ks.find(|&t| s.threads[t].state.runnable());
        // Other threads of this process first, then other processes, then
        // the current thread itself.
        let mut pick = here(self, self.cur + 1..n).map(|t| (None, t));
        if pick.is_none() {
            let mut order: Vec<usize> = (0..self.procs.len()).collect();
            order.sort_by_key(|&k| self.procs[k].pid.wrapping_sub(self.pid + 1));
            pick = order.into_iter().find_map(|k| {
                let p = &self.procs[k];
                let n = p.threads.len();
                (0..n).map(|i| (p.cur + i) % n).find(|&t| p.threads[t].state.runnable()).map(|t| (Some(k), t))
            });
        }
        if pick.is_none() {
            pick = here(self, 0..(self.cur + 1).min(n)).map(|t| (None, t));
        }
        if pick.is_none() {
            // Nothing runnable: time out the first timed wait, if any.
            // (Time is virtual: a timeout expires when nothing else can run.)
            let timed = |th: &Thread| {
                matches!(th.state, TState::Futex { timed: true, .. } | TState::Blocked(Block::Poll { timed: true, .. }))
            };
            pick = (0..n).find(|&t| timed(&self.threads[t])).map(|t| (None, t)).or_else(|| {
                self.procs.iter().enumerate().find_map(|(k, p)| p.threads.iter().position(timed).map(|t| (Some(k), t)))
            });
            if let Some((k, t)) = pick {
                if let Some(k) = k {
                    self.swap_proc(k);
                }
                if matches!(self.threads[t].state, TState::Futex { .. }) {
                    self.set_ret(t, -ETIMEDOUT);
                } else {
                    self.threads[t].timed_out = true;
                    let cpu = if t == self.cur { &mut self.m.cpu } else { &mut self.threads[t].cpu };
                    cpu.pc -= 4; // rerun the poll, which now reports the timeout
                }
                self.threads[t].state = TState::Runnable;
                self.switch_to(t);
                return true;
            }
        }
        match pick {
            Some((k, t)) => {
                if let Some(k) = k {
                    self.swap_proc(k);
                }
                self.switch_to(t);
                true
            }
            None => false,
        }
    }

    fn live_threads(&self) -> usize {
        self.threads.iter().filter(|t| !matches!(t.state, TState::Dead)).count()
    }

    /// Block the current thread until `b` is ready; the syscall then reruns.
    fn block(&mut self, b: Block) -> Flow {
        self.threads[self.cur].state = TState::Blocked(b);
        Flow::Switch
    }

    /// End the running process. The first process ending ends the run;
    /// any other becomes a zombie until its parent reaps it with `wait4`.
    fn exit_process(&mut self, how: Term) -> Flow {
        if self.pid == PID {
            return match how {
                Term::Code(c) => Flow::Exit(c),
                Term::Sig(s) => Flow::Signal(s),
            };
        }
        if self.trace {
            let what = match how {
                Term::Code(c) => format!("exited with {c}"),
                Term::Sig(s) => format!("killed by signal {s}"),
            };
            eprintln!("[strace] process {} {what}", self.pid);
        }
        self.ended = Some(how);
        let parent = self.ppid;
        if let Some(p) = self.procs.iter_mut().find(|p| p.pid == parent && p.ended.is_none()) {
            if p.sigact[SIGCHLD].caught() {
                p.sigpend |= bit(SIGCHLD);
            }
        }
        for t in &mut self.threads {
            t.state = TState::Dead;
        }
        // Free its memory and close its files (pipe readers then see EOF).
        self.retired_other += self.m.retired;
        self.m = Machine::new(Memory::new(RAM_BASE, 0));
        self.vfs = Vfs::new(None);
        // Orphans: nobody will wait for them, so reap them right away.
        let me = self.pid;
        self.procs.retain(|p| !(p.ppid == me && p.ended.is_some()));
        for p in &mut self.procs {
            if p.ppid == me {
                p.ppid = 1;
            }
        }
        Flow::Switch
    }

    /// Terminate process `pid` by signal `sig` (default action: no handlers yet).
    fn kill_pid(&mut self, pid: u64, sig: i32) -> Flow {
        if pid == self.pid {
            return self.exit_process(Term::Sig(sig));
        }
        let Some(k) = self.procs.iter().position(|p| p.pid == pid) else {
            return Flow::Ret(-ESRCH);
        };
        if self.procs[k].ended.is_some() {
            return Flow::Ret(0);
        }
        self.swap_proc(k);
        let f = self.exit_process(Term::Sig(sig));
        if matches!(f, Flow::Signal(_)) {
            return f; // the first process was killed: the run is over
        }
        self.swap_proc(k);
        Flow::Ret(0)
    }

    fn futex_wake(&mut self, addr: u64, n: u64, bitset: u32) -> i64 {
        let mut woken = 0;
        for t in 0..self.threads.len() {
            if woken >= n {
                break;
            }
            if let TState::Futex { addr: a, bitset: b, .. } = self.threads[t].state {
                if a == addr && b & bitset != 0 {
                    self.threads[t].state = TState::Runnable;
                    self.set_ret(t, 0);
                    woken += 1;
                }
            }
        }
        woken as i64
    }

    // ---------------------------------------------------------- main loop

    /// Run until the guest exits, stops, faults, or `budget` instructions retire.
    pub fn run(&mut self, out: &mut dyn Write, mut budget: u64) -> Result<Outcome, Fault> {
        loop {
            if budget == 0 {
                return Ok(Outcome::Stopped(Exit::Limit));
            }
            // Pending signals are delivered before the thread runs on.
            let flow = match self.take_signal() {
                Some(flow) => flow,
                None => {
                    let shared = self.live_threads() > 1 || !self.procs.is_empty();
                    let slice = if shared { budget.min(SLICE) } else { budget };
                    let start = self.m.retired;
                    let res = self.m.run(slice);
                    budget = budget.saturating_sub(self.m.retired - start);
                    match res {
                        Ok(Exit::Limit) => {
                            self.schedule();
                            continue;
                        }
                        Ok(Exit::Svc(_)) => self.syscall(out),
                        Err(f) => match self.fault(f) {
                            Some(flow) => flow,
                            None => return Err(f),
                        },
                        // A trap in a child process kills just that process.
                        Ok(_) if self.pid != PID => self.exit_process(Term::Sig(SIGTRAP as i32)),
                        Ok(other) => return Ok(Outcome::Stopped(other)),
                    }
                }
            };
            match flow {
                Flow::Ret(r) => self.m.cpu.x[0] = r as u64,
                Flow::Keep => {}
                Flow::Yield(r) => {
                    self.m.cpu.x[0] = r as u64;
                    self.schedule();
                }
                Flow::Switch => {
                    if !self.schedule() {
                        let _ = out.flush();
                        return Ok(Outcome::Deadlock);
                    }
                }
                Flow::Exit(c) => {
                    let _ = out.flush();
                    return Ok(Outcome::Exited(c));
                }
                Flow::Signal(s) => {
                    let _ = out.flush();
                    return Ok(Outcome::Signaled(s));
                }
            }
        }
    }

    // ---------------------------------------------------------- signals

    fn cur_mask(&self) -> u64 {
        self.threads[self.cur].mask
    }

    /// Take one pending, unblocked signal for the running thread and act on
    /// it: run its handler, terminate the process, or drop it.
    fn take_signal(&mut self) -> Option<Flow> {
        let th = &self.threads[self.cur];
        let pend = (th.pending | self.sigpend) & !th.mask;
        if pend == 0 || !th.state.runnable() {
            return None;
        }
        let sig = pend.trailing_zeros() as usize + 1;
        let b = bit(sig);
        if th.pending & b != 0 {
            self.threads[self.cur].pending &= !b;
        } else {
            self.sigpend &= !b;
        }
        let act = self.sigact[sig];
        Some(if act.caught() {
            self.deliver(sig, Origin::User { pid: 0, tkill: false })
        } else if act.handler == SIG_DFL && default_terminates(sig) {
            self.exit_process(Term::Sig(sig as i32))
        } else {
            Flow::Keep
        })
    }

    /// Enter the handler for `sig` on the running thread.
    fn deliver(&mut self, sig: usize, origin: Origin) -> Flow {
        let act = self.sigact[sig];
        let th = &mut self.threads[self.cur];
        let restore = th.saved_mask.take().unwrap_or(th.mask);
        let alt = th.alt;
        let sp = self.m.cpu.sp();
        let use_alt = act.flags & SA_ONSTACK != 0 && alt.size > 0 && alt.flags & SS_DISABLE == 0 && !alt.contains(sp);
        let top = if use_alt { alt.sp + alt.size } else { sp };
        if self.trace {
            eprintln!("[strace {}] --- signal {sig} -> handler {:#x}", th.tid, act.handler);
        }
        if push_frame(&mut self.m, top, sig, origin, &act, restore, alt).is_err() {
            // No room for the frame: the kernel kills the process.
            return self.exit_process(Term::Sig(SIGSEGV as i32));
        }
        let th = &mut self.threads[self.cur];
        let own = if act.flags & SA_NODEFER == 0 { bit(sig) } else { 0 };
        th.mask = (th.mask | act.mask | own) & !UNBLOCKABLE;
        if act.flags & SA_RESETHAND != 0 {
            self.sigact[sig] = SigAct::default();
        }
        Flow::Keep
    }

    /// A CPU fault: run the guest's SIGSEGV/SIGILL/SIGBUS handler if it has
    /// one (Android's runtime relies on this), else kill the process. `None`
    /// means the first process crashed: the run ends with the fault.
    fn fault(&mut self, f: Fault) -> Option<Flow> {
        let (sig, pc, addr) = match f {
            Fault::Unmapped { addr, pc } => (SIGSEGV, pc, addr),
            Fault::Undefined { pc, .. } => (SIGILL, pc, pc),
            Fault::MisalignedPc { pc } => (SIGBUS, pc, pc),
        };
        if self.sigact[sig].caught() && self.cur_mask() & bit(sig) == 0 {
            self.m.cpu.pc = pc;
            // si_code: SEGV_MAPERR / ILL_ILLOPC / BUS_ADRALN are all 1.
            return Some(self.deliver(sig, Origin::Fault { addr, code: 1 }));
        }
        if self.pid == PID {
            return None;
        }
        eprintln!("[hf] process {}: {f}", self.pid);
        Some(self.exit_process(Term::Sig(sig as i32)))
    }

    fn syscall(&mut self, out: &mut dyn Write) -> Flow {
        let n = self.m.cpu.x[8];
        let a: [u64; 6] = std::array::from_fn(|i| self.m.cpu.x[i]);
        let tid = self.tid();
        let flow = self.dispatch(n, a, out);
        if self.trace {
            let r = match &flow {
                Flow::Ret(r) | Flow::Yield(r) => r.to_string(),
                Flow::Switch => "(blocked/exited)".into(),
                Flow::Exit(c) => format!("(exit {c})"),
                Flow::Signal(s) => format!("(signal {s})"),
                Flow::Keep => "0 (new program)".into(),
            };
            eprintln!("[strace {tid}] {}({:#x}, {:#x}, {:#x}, {:#x}) = {r}", name(n), a[0], a[1], a[2], a[3]);
        }
        flow
    }

    fn write_out(&mut self, fd: u64, data: &[u8], out: &mut dyn Write) -> i64 {
        match self.vfs.write(fd as i64, data) {
            Ok(WriteTo::Out(d)) => {
                let _ = out.write_all(d);
                d.len() as i64
            }
            Ok(WriteTo::Done(n)) => n,
            Err(e) => -e,
        }
    }

    fn iovecs(&self, iov: u64, cnt: u64) -> Result<Vec<(u64, u64)>, i64> {
        (0..cnt.min(1024))
            .map(|k| {
                let base = self.m.mem.read(iov + k * 16, 3).map_err(|_| EFAULT)?;
                let len = self.m.mem.read(iov + k * 16 + 8, 3).map_err(|_| EFAULT)?;
                Ok((base, len))
            })
            .collect()
    }

    fn dispatch(&mut self, n: u64, a: [u64; 6], out: &mut dyn Write) -> Flow {
        let r = |v: Result<i64, i64>| Flow::Ret(v.unwrap_or_else(|e| -e));
        let fd = a[0] as i64;
        match n {
            nr::EXIT_GROUP => self.exit_process(Term::Code(a[0] as i32)),
            nr::EXIT => {
                let t = self.cur;
                let clear = self.threads[t].clear_tid;
                if clear != 0 {
                    let _ = self.write_bytes(clear, &0u32.to_le_bytes());
                    self.futex_wake(clear, 1, u32::MAX);
                }
                self.threads[t].state = TState::Dead;
                self.last_exit = a[0] as i32;
                if self.live_threads() == 0 {
                    return self.exit_process(Term::Code(self.last_exit));
                }
                Flow::Switch
            }
            nr::WRITE => match self.read_bytes(a[1], a[2]) {
                Ok(buf) => {
                    let w = self.write_out(a[0], &buf, out);
                    self.io_result(fd, w, 0)
                }
                Err(e) => Flow::Ret(-e),
            },
            nr::WRITEV => {
                let iov = match self.iovecs(a[1], a[2]) {
                    Ok(v) => v,
                    Err(e) => return Flow::Ret(-e),
                };
                let mut total = 0;
                for (base, len) in iov {
                    let w = match self.read_bytes(base, len) {
                        Ok(buf) => self.write_out(a[0], &buf, out),
                        Err(e) => -e,
                    };
                    if w < 0 {
                        return self.io_result(fd, w, total);
                    }
                    total += w;
                    if (w as u64) < len {
                        break; // short write (pipe full)
                    }
                }
                Flow::Ret(total)
            }
            nr::PWRITE64 => r((|| {
                let buf = self.read_bytes(a[1], a[2])?;
                self.vfs.pwrite(fd, &buf, a[3]).map(|n| n as i64)
            })()),
            nr::READ => {
                let res: Result<i64, i64> = (|| {
                    let mut buf = vec![0; a[2].min(1 << 24) as usize];
                    let k = self.vfs.read(fd, &mut buf)?;
                    self.write_bytes(a[1], &buf[..k])?;
                    Ok(k as i64)
                })();
                self.io_result(fd, res.unwrap_or_else(|e| -e), 0)
            }
            nr::READV => {
                let mut total = 0;
                let res: Result<i64, i64> = (|| {
                    for (base, len) in self.iovecs(a[1], a[2])? {
                        let mut buf = vec![0; len.min(1 << 24) as usize];
                        let k = self.vfs.read(fd, &mut buf)?;
                        self.write_bytes(base, &buf[..k])?;
                        total += k as i64;
                        if k < buf.len() {
                            break;
                        }
                    }
                    Ok(0)
                })();
                match res {
                    Ok(_) => Flow::Ret(total),
                    Err(e) => self.io_result(fd, -e, total),
                }
            }
            nr::PIPE2 => r((|| {
                let (rd, wr) = self.vfs.pipe(a[1])?;
                let mut b = (rd as u32).to_le_bytes().to_vec();
                b.extend((wr as u32).to_le_bytes());
                if let Err(e) = self.write_bytes(a[0], &b) {
                    let _ = self.vfs.close(rd);
                    let _ = self.vfs.close(wr);
                    return Err(e);
                }
                Ok(0)
            })()),
            nr::PREAD64 => r((|| {
                let mut buf = vec![0; a[2].min(1 << 24) as usize];
                let k = self.vfs.pread(fd, &mut buf, a[3])?;
                self.write_bytes(a[1], &buf[..k])?;
                Ok(k as i64)
            })()),
            nr::OPENAT => r((|| {
                let path = self.read_cstr(a[1])?;
                self.vfs.open(a[0] as i64, &path, a[2])
            })()),
            nr::CLOSE => r(self.vfs.close(fd).map(|_| 0)),
            nr::LSEEK => r(self.vfs.lseek(fd, a[1] as i64, a[2]).map(|p| p as i64)),
            nr::FTRUNCATE => r(self.vfs.ftruncate(fd, a[1]).map(|_| 0)),
            nr::FSYNC => r(self.vfs.fd(fd).map(|_| 0)),
            nr::DUP => r(self.vfs.dup(fd, 0, None, false)),
            nr::DUP3 => r(if a[0] == a[1] { Err(EINVAL) } else { self.vfs.dup(fd, 0, Some(a[1] as usize), a[2] & O_CLOEXEC != 0) }),
            nr::FCNTL => r(match a[1] {
                0 | 1030 => self.vfs.dup(fd, a[2] as usize, None, a[1] == 1030), // F_DUPFD, F_DUPFD_CLOEXEC
                1 => self.vfs.fd(fd).map(|f| f.cloexec as i64),                // F_GETFD
                2 => self.vfs.set_cloexec(fd, a[2] & 1 != 0).map(|_| 0),       // F_SETFD
                3 => self.vfs.fd(fd).map(|f| f.flags as i64 & !(O_CLOEXEC as i64)), // F_GETFL
                4 => self.vfs.set_status_flags(fd, a[2]).map(|_| 0),           // F_SETFL
                _ => Err(EINVAL),
            }),
            nr::IOCTL => r(self.vfs.fd(fd).and(Err(ENOTTY))),
            nr::GETDENTS64 => r((|| {
                let recs = self.vfs.getdents(fd, a[2] as usize)?;
                self.write_bytes(a[1], &recs)?;
                Ok(recs.len() as i64)
            })()),
            nr::FSTAT => r((|| {
                let st = self.vfs.fstat(fd)?;
                self.write_bytes(a[1], &st.to_bytes()).map(|_| 0)
            })()),
            nr::NEWFSTATAT => r((|| {
                const AT_EMPTY_PATH: u64 = 0x1000;
                let path = self.read_cstr(a[1])?;
                let st = if path.is_empty() && a[3] & AT_EMPTY_PATH != 0 {
                    self.vfs.fstat(fd)?
                } else {
                    const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
                    let g = self.vfs.resolve(fd, &path)?;
                    if a[3] & AT_SYMLINK_NOFOLLOW != 0 {
                        self.vfs.lstat_path(&g)?
                    } else {
                        self.vfs.stat_path(&g)?
                    }
                };
                self.write_bytes(a[2], &st.to_bytes()).map(|_| 0)
            })()),
            nr::FACCESSAT | nr::FACCESSAT2 => r((|| {
                let path = self.read_cstr(a[1])?;
                let g = self.vfs.resolve(fd, &path)?;
                self.vfs.stat_path(&g).map(|_| 0)
            })()),
            nr::READLINKAT => r((|| {
                let path = self.read_cstr(a[1])?;
                let target = if path == "/proc/self/exe" {
                    self.exe.clone()
                } else {
                    let g = self.vfs.resolve(fd, &path)?;
                    self.vfs.readlink(&g)?
                }
                .into_bytes();
                let k = target.len().min(a[3] as usize);
                self.write_bytes(a[2], &target[..k])?;
                Ok(k as i64)
            })()),
            nr::SYMLINKAT => r((|| {
                let target = self.read_cstr(a[0])?;
                let g = self.vfs.resolve(a[1] as i64, &self.read_cstr(a[2])?)?;
                self.vfs.symlink(&target, &g).map(|_| 0)
            })()),
            nr::LINKAT => r((|| {
                const AT_SYMLINK_FOLLOW: u64 = 0x400;
                let from = self.vfs.resolve(fd, &self.read_cstr(a[1])?)?;
                let to = self.vfs.resolve(a[2] as i64, &self.read_cstr(a[3])?)?;
                self.vfs.link(&from, &to, a[4] & AT_SYMLINK_FOLLOW != 0).map(|_| 0)
            })()),
            nr::MKDIRAT => r((|| {
                let g = self.vfs.resolve(fd, &self.read_cstr(a[1])?)?;
                self.vfs.mkdir(&g).map(|_| 0)
            })()),
            nr::UNLINKAT => r((|| {
                let g = self.vfs.resolve(fd, &self.read_cstr(a[1])?)?;
                self.vfs.unlink(&g, a[2] & 0x200 != 0).map(|_| 0) // AT_REMOVEDIR
            })()),
            nr::RENAMEAT | nr::RENAMEAT2 => r((|| {
                let from = self.vfs.resolve(fd, &self.read_cstr(a[1])?)?;
                let to = self.vfs.resolve(a[2] as i64, &self.read_cstr(a[3])?)?;
                self.vfs.rename(&from, &to).map(|_| 0)
            })()),
            nr::CHDIR => r((|| {
                let g = self.vfs.resolve(AT_FDCWD, &self.read_cstr(a[0])?)?;
                self.vfs.chdir(&g).map(|_| 0)
            })()),
            nr::GETCWD => r((|| {
                let mut cwd = self.vfs.cwd.clone().into_bytes();
                cwd.push(0);
                if (a[1] as usize) < cwd.len() {
                    return Err(34); // ERANGE
                }
                self.write_bytes(a[0], &cwd)?;
                Ok(cwd.len() as i64)
            })()),

            nr::SET_TID_ADDRESS => {
                self.threads[self.cur].clear_tid = a[0];
                Flow::Ret(self.tid() as i64)
            }
            nr::GETPID => Flow::Ret(self.pid as i64),
            nr::GETTID => Flow::Ret(self.tid() as i64),
            nr::GETPPID => Flow::Ret(self.ppid as i64),
            // One session, each process its own group leader.
            nr::GETPGID | nr::GETSID => Flow::Ret(if a[0] == 0 { self.pid as i64 } else { a[0] as i64 }),
            nr::SETSID => Flow::Ret(self.pid as i64),
            nr::SETPGID => Flow::Ret(0),
            nr::UMASK => Flow::Ret(0o022),
            nr::GETUID | nr::GETEUID | nr::GETGID | nr::GETEGID => Flow::Ret(0),
            nr::RT_SIGACTION => r((|| {
                let sig = a[0] as usize;
                if !(1..=64).contains(&sig) || (a[1] != 0 && UNBLOCKABLE & bit(sig) != 0) {
                    return Err(EINVAL);
                }
                let old = self.sigact[sig];
                if a[1] != 0 {
                    let mut act = SigAct::from_bytes(&self.read_bytes(a[1], 32)?);
                    act.mask &= !UNBLOCKABLE;
                    self.sigact[sig] = act;
                    if !act.caught() {
                        // Signals that would now be dropped are discarded.
                        self.sigpend &= !bit(sig);
                        for t in &mut self.threads {
                            t.pending &= !bit(sig);
                        }
                    }
                }
                if a[2] != 0 {
                    self.write_bytes(a[2], &old.to_bytes())?;
                }
                Ok(0)
            })()),
            nr::RT_SIGPROCMASK => r((|| {
                let t = self.cur;
                let old = self.threads[t].mask;
                if a[1] != 0 {
                    let set = self.m.mem.read(a[1], 3).map_err(|_| EFAULT)?;
                    let new = match a[0] {
                        0 => old | set,  // SIG_BLOCK
                        1 => old & !set, // SIG_UNBLOCK
                        2 => set,        // SIG_SETMASK
                        _ => return Err(EINVAL),
                    };
                    self.threads[t].mask = new & !UNBLOCKABLE;
                }
                if a[2] != 0 {
                    self.write_bytes(a[2], &old.to_le_bytes())?;
                }
                Ok(0)
            })()),
            nr::RT_SIGPENDING => {
                let p = (self.threads[self.cur].pending | self.sigpend) & self.cur_mask();
                r(self.write_bytes(a[0], &p.to_le_bytes()).map(|_| 0))
            }
            nr::RT_SIGSUSPEND => match self.m.mem.read(a[0], 3) {
                Ok(set) => {
                    let th = &mut self.threads[self.cur];
                    th.saved_mask = Some(th.mask);
                    th.mask = set & !UNBLOCKABLE;
                    self.block(Block::Signal)
                }
                Err(_) => Flow::Ret(-EFAULT),
            },
            nr::RT_SIGRETURN => match pop_frame(&mut self.m) {
                Ok(mask) => {
                    self.threads[self.cur].mask = mask;
                    Flow::Keep
                }
                Err(_) => self.exit_process(Term::Sig(SIGSEGV as i32)),
            },
            nr::SIGALTSTACK => r((|| {
                const MINSIGSTKSZ: u64 = 5120;
                let t = self.cur;
                let old = self.threads[t].alt;
                let sp = self.m.cpu.sp();
                if a[0] != 0 {
                    if old.contains(sp) {
                        return Err(EPERM); // can't change it while running on it
                    }
                    let b = self.read_bytes(a[0], 24)?;
                    let ss_sp = u64::from_le_bytes(b[0..8].try_into().unwrap());
                    let flags = i32::from_le_bytes(b[8..12].try_into().unwrap());
                    let size = u64::from_le_bytes(b[16..24].try_into().unwrap());
                    self.threads[t].alt = if flags & SS_DISABLE != 0 {
                        AltStack::default()
                    } else if size < MINSIGSTKSZ {
                        return Err(ENOMEM);
                    } else {
                        AltStack { sp: ss_sp, flags: 0, size }
                    };
                }
                if a[1] != 0 {
                    let flags = if old.size == 0 { SS_DISABLE } else if old.contains(sp) { SS_ONSTACK } else { 0 };
                    self.write_bytes(a[1], &AltStack { flags, ..old }.to_bytes())?;
                }
                Ok(0)
            })()),
            nr::SET_ROBUST_LIST | nr::PRCTL => Flow::Ret(0),
            nr::MPROTECT | nr::MADVISE => Flow::Ret(0),
            nr::SCHED_YIELD | nr::NANOSLEEP | nr::CLOCK_NANOSLEEP => Flow::Yield(0),
            nr::SCHED_GETAFFINITY => r(self.write_bytes(a[2], &1u64.to_le_bytes()).map(|_| 8)),
            nr::WAIT4 => self.wait4(a),
            nr::PPOLL => self.ppoll(a),
            nr::PSELECT6 => self.pselect6(a),
            nr::EXECVE => self.execve(a),
            nr::KILL => {
                let (pid, sig) = (a[0] as i32 as i64, a[1] as usize);
                // 0 / negative = process group: every process is its own group here.
                let pid = if pid <= 0 { if pid < -1 { -pid as u64 } else { self.pid } } else { pid as u64 };
                self.signal(pid, None, sig)
            }
            nr::TKILL | nr::TGKILL => {
                let (tid, sig) = if n == nr::TGKILL { (a[1], a[2] as usize) } else { (a[0], a[1] as usize) };
                let owner = if self.threads.iter().any(|t| t.tid == tid) {
                    Some(self.pid)
                } else {
                    self.procs.iter().find(|p| p.threads.iter().any(|t| t.tid == tid)).map(|p| p.pid)
                };
                match owner {
                    Some(pid) => self.signal(pid, Some(tid), sig),
                    None => Flow::Ret(-ESRCH),
                }
            }
            nr::GETRLIMIT | nr::PRLIMIT64 => r((|| {
                let (res, old) = if n == nr::GETRLIMIT { (a[0], a[1]) } else { (a[1], a[3]) };
                if old != 0 {
                    let cur = match res {
                        3 => STACK_SIZE, // RLIMIT_STACK
                        7 => 1024,       // RLIMIT_NOFILE
                        _ => u64::MAX,
                    };
                    let mut b = cur.to_le_bytes().to_vec();
                    b.extend(cur.to_le_bytes());
                    self.write_bytes(old, &b)?;
                }
                Ok(0)
            })()),
            nr::SYSINFO => r({
                let mut b = vec![0u8; 112];
                b[0..8].copy_from_slice(&self.started.elapsed().as_secs().to_le_bytes());
                b[32..40].copy_from_slice(&(self.m.mem.len() as u64).to_le_bytes()); // totalram
                b[40..48].copy_from_slice(&((self.mmap_top - self.mmap_floor) / 2).to_le_bytes()); // freeram
                b[80..82].copy_from_slice(&(self.live_threads() as u16).to_le_bytes()); // procs
                b[104..108].copy_from_slice(&1u32.to_le_bytes()); // mem_unit
                self.write_bytes(a[0], &b).map(|_| 0)
            }),
            nr::CLOCK_GETTIME => r({
                let d = if a[0] == 0 {
                    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
                } else {
                    self.started.elapsed()
                };
                let mut b = d.as_secs().to_le_bytes().to_vec();
                b.extend((d.subsec_nanos() as u64).to_le_bytes());
                self.write_bytes(a[1], &b).map(|_| 0)
            }),
            nr::UNAME => {
                let mut buf = vec![0u8; 65 * 6];
                for (i, f) in ["Linux", "hyperfluid", "6.6.0-hyperfluid", "#1 SMP", "aarch64", ""].iter().enumerate() {
                    buf[i * 65..i * 65 + f.len()].copy_from_slice(f.as_bytes());
                }
                r(self.write_bytes(a[0], &buf).map(|_| 0))
            }
            nr::GETRANDOM => {
                let bytes: Vec<u8> = (0..a[1].min(1 << 20)).map(|_| self.next_random() as u8).collect();
                r(self.write_bytes(a[0], &bytes).map(|_| bytes.len() as i64))
            }

            nr::FUTEX => self.futex(a),
            nr::CLONE => {
                use clone_flags::*;
                // vfork shares memory only until the child execs or exits; a
                // copy behaves the same for programs that follow the rules.
                if a[0] & CLONE_VM == 0 || a[0] & CLONE_VFORK != 0 {
                    self.fork(a)
                } else {
                    self.clone_thread(a)
                }
            }

            nr::BRK => {
                let want = a[0];
                if want >= self.brk_start && want <= self.brk_start + BRK_MAX {
                    if want > self.brk && self.zero(self.brk, want - self.brk).is_err() {
                        return Flow::Ret(self.brk as i64);
                    }
                    self.brk = want;
                }
                Flow::Ret(self.brk as i64)
            }
            nr::MMAP => r(self.mmap(a)),
            nr::MUNMAP => {
                // Give back space only when it is the most recent mapping.
                if a[0] == self.mmap_top {
                    self.mmap_top += page_up(a[1]);
                }
                Flow::Ret(0)
            }
            nr::STATX | nr::RSEQ | nr::MEMBARRIER => Flow::Ret(-ENOSYS),
            _ => Flow::Ret(-ENOSYS),
        }
    }

    fn mmap(&mut self, a: [u64; 6]) -> Result<i64, i64> {
        const MAP_FIXED: u64 = 0x10;
        const MAP_ANONYMOUS: u64 = 0x20;
        let (addr, len, flags, fd, off) = (a[0], page_up(a[1]), a[3], a[4] as i64, a[5]);
        if len == 0 || off % PAGE != 0 {
            return Err(EINVAL);
        }
        let at = if flags & MAP_FIXED != 0 {
            if addr % PAGE != 0 {
                return Err(EINVAL);
            }
            addr
        } else {
            self.alloc_mmap(len).ok_or(ENOMEM)?
        };
        self.zero(at, len).map_err(|_| ENOMEM)?;
        if flags & MAP_ANONYMOUS == 0 {
            // File mapping: copy the contents in. Writes are not reflected back
            // to the file (MAP_SHARED write-back comes later).
            let f = self.vfs.fd(fd)?;
            if !matches!(f.node, crate::vfs::Node::File(_)) {
                return Err(ENODEV);
            }
            let mut buf = vec![0; len as usize];
            let k = self.vfs.pread(fd, &mut buf, off)?;
            self.write_bytes(at, &buf[..k]).map_err(|_| ENOMEM)?;
        }
        Ok(at as i64)
    }

    fn futex(&mut self, a: [u64; 6]) -> Flow {
        const WAIT: u64 = 0;
        const WAKE: u64 = 1;
        const REQUEUE: u64 = 3;
        const CMP_REQUEUE: u64 = 4;
        const WAIT_BITSET: u64 = 9;
        const WAKE_BITSET: u64 = 10;
        let (addr, op, val) = (a[0], a[1] & 0x7f, a[2]);
        match op {
            WAIT | WAIT_BITSET => {
                let cur = match self.read_u32(addr) {
                    Ok(v) => v,
                    Err(e) => return Flow::Ret(-e),
                };
                if cur != val as u32 {
                    return Flow::Ret(-EAGAIN);
                }
                let bitset = if op == WAIT_BITSET { a[5] as u32 } else { u32::MAX };
                self.threads[self.cur].state = TState::Futex { addr, bitset, timed: a[3] != 0 };
                Flow::Switch
            }
            WAKE | WAKE_BITSET => {
                let bitset = if op == WAKE_BITSET { a[5] as u32 } else { u32::MAX };
                Flow::Ret(self.futex_wake(addr, val, bitset))
            }
            REQUEUE | CMP_REQUEUE => {
                if op == CMP_REQUEUE && self.read_u32(addr).map(|v| v != a[5] as u32).unwrap_or(true) {
                    return Flow::Ret(-EAGAIN);
                }
                let woken = self.futex_wake(addr, val, u32::MAX);
                let mut moved = 0;
                for t in &mut self.threads {
                    if moved >= a[3] {
                        break;
                    }
                    if let TState::Futex { addr: w, .. } = &mut t.state {
                        if *w == addr {
                            *w = a[4];
                            moved += 1;
                        }
                    }
                }
                Flow::Ret(woken + moved as i64)
            }
            _ => Flow::Ret(-ENOSYS),
        }
    }

    fn clone_thread(&mut self, a: [u64; 6]) -> Flow {
        use clone_flags::*;
        let (flags, stack, ptid, tls, ctid) = (a[0], a[1], a[2], a[3], a[4]);
        let tid = self.next_tid;
        self.next_tid += 1;
        let mut cpu = self.m.cpu.clone();
        cpu.x[0] = 0;
        cpu.excl = None;
        if stack != 0 {
            cpu.set_sp(stack);
        }
        if flags & CLONE_SETTLS != 0 {
            cpu.tpidr_el0 = tls;
        }
        let tid32 = (tid as u32).to_le_bytes();
        if flags & CLONE_PARENT_SETTID != 0 && self.write_bytes(ptid, &tid32).is_err() {
            return Flow::Ret(-EFAULT);
        }
        if flags & CLONE_CHILD_SETTID != 0 && self.write_bytes(ctid, &tid32).is_err() {
            return Flow::Ret(-EFAULT);
        }
        let clear_tid = if flags & CLONE_CHILD_CLEARTID != 0 { ctid } else { 0 };
        let mask = self.cur_mask();
        self.threads.push(Thread::new(tid, cpu, clear_tid, mask));
        Flow::Ret(tid as i64)
    }

    // ---------------------------------------------------------- processes

    /// Map an I/O result: wait if it would block, raise SIGPIPE on a pipe
    /// with no readers, and report partial progress (`done`) over an error.
    fn io_result(&mut self, fd: i64, r: i64, done: i64) -> Flow {
        if r >= 0 {
            return Flow::Ret(r);
        }
        if done > 0 {
            return Flow::Ret(done);
        }
        if r == -EBLOCK {
            return match self.vfs.wait_on(fd) {
                Some(w) => self.block(Block::Pipe(w)),
                None => Flow::Ret(-EAGAIN),
            };
        }
        if r == -EPIPE {
            let act = self.sigact[SIGPIPE];
            if act.caught() {
                self.threads[self.cur].pending |= bit(SIGPIPE); // handler runs, then write fails with EPIPE
            } else if act.handler == SIG_DFL && self.cur_mask() & bit(SIGPIPE) == 0 {
                return self.exit_process(Term::Sig(SIGPIPE as i32));
            }
        }
        Flow::Ret(r)
    }

    /// Send `sig` to process `pid` (to thread `tid` for tgkill). A caught
    /// signal is queued for delivery; otherwise the default action
    /// (terminate, or nothing for SIGCHLD and friends) or SIG_IGN applies.
    fn signal(&mut self, pid: u64, tid: Option<u64>, sig: usize) -> Flow {
        if sig > 64 {
            return Flow::Ret(-EINVAL);
        }
        let target = if pid == self.pid {
            None
        } else {
            match self.procs.iter().position(|p| p.pid == pid && p.ended.is_none()) {
                Some(k) => Some(k),
                None => return Flow::Ret(-ESRCH),
            }
        };
        if sig == 0 {
            return Flow::Ret(0);
        }
        let act = match target {
            None => self.sigact[sig],
            Some(k) => self.procs[k].sigact[sig],
        };
        if sig == SIGKILL || (act.handler == SIG_DFL && default_terminates(sig)) {
            return self.kill_pid(pid, sig as i32);
        }
        if !act.caught() {
            return Flow::Ret(0);
        }
        let (threads, sigpend) = match target {
            None => (&mut self.threads, &mut self.sigpend),
            Some(k) => {
                let p = &mut self.procs[k];
                (&mut p.threads, &mut p.sigpend)
            }
        };
        match tid.and_then(|t| threads.iter_mut().find(|th| th.tid == t)) {
            Some(th) => th.pending |= bit(sig),
            None => *sigpend |= bit(sig),
        }
        Flow::Ret(0)
    }

    fn fork(&mut self, a: [u64; 6]) -> Flow {
        use clone_flags::*;
        let (flags, stack, ptid, tls, ctid) = (a[0], a[1], a[2], a[3], a[4]);
        let vfs = match self.vfs.fork() {
            Ok(v) => v,
            Err(e) => return Flow::Ret(-e),
        };
        let pid = self.next_tid;
        self.next_tid += 1;
        let mut m = self.m.fork();
        m.cpu.x[0] = 0;
        m.cpu.excl = None;
        if stack != 0 {
            m.cpu.set_sp(stack);
        }
        if flags & CLONE_SETTLS != 0 {
            m.cpu.tpidr_el0 = tls;
        }
        let pid32 = (pid as u32).to_le_bytes();
        if flags & CLONE_CHILD_SETTID != 0 {
            let _ = m.load(ctid, &pid32);
        }
        if flags & CLONE_PARENT_SETTID != 0 {
            let _ = self.write_bytes(ptid, &pid32);
        }
        let clear_tid = if flags & CLONE_CHILD_CLEARTID != 0 { ctid } else { 0 };
        let cpu = m.cpu.clone();
        let mut thread = Thread::new(pid, cpu, clear_tid, self.cur_mask());
        thread.alt = self.threads[self.cur].alt;
        self.procs.push(Parked {
            pid,
            ppid: self.pid,
            m,
            vfs,
            threads: vec![thread],
            cur: 0,
            brk_start: self.brk_start,
            brk: self.brk,
            mmap_top: self.mmap_top,
            mmap_floor: self.mmap_floor,
            exe: self.exe.clone(),
            last_exit: 0,
            sigact: self.sigact,
            sigpend: 0,
            ended: None,
        });
        Flow::Ret(pid as i64)
    }

    /// A `struct timespec` timeout: None = wait forever, Some(true) = zero.
    fn timeout_is_zero(&self, ptr: u64) -> Result<Option<bool>, i64> {
        if ptr == 0 {
            return Ok(None);
        }
        let b = self.read_bytes(ptr, 16)?;
        Ok(Some(b.iter().all(|&x| x == 0)))
    }

    fn ppoll(&mut self, a: [u64; 6]) -> Flow {
        let (ptr, n) = (a[0], a[1]);
        if n > 1024 {
            return Flow::Ret(-EINVAL);
        }
        let mut fds = match self.read_bytes(ptr, n * 8) {
            Ok(b) => b,
            Err(e) => return Flow::Ret(-e),
        };
        let zero = match self.timeout_is_zero(a[2]) {
            Ok(z) => z,
            Err(e) => return Flow::Ret(-e),
        };
        let timed_out = std::mem::take(&mut self.threads[self.cur].timed_out);
        let (mut ready, mut waits) = (0, Vec::new());
        for i in 0..n as usize {
            let fd = i32::from_le_bytes(fds[i * 8..i * 8 + 4].try_into().unwrap()) as i64;
            let events = i16::from_le_bytes(fds[i * 8 + 4..i * 8 + 6].try_into().unwrap());
            let rev = if fd < 0 { 0 } else { self.vfs.poll(fd, events) };
            fds[i * 8 + 6..i * 8 + 8].copy_from_slice(&rev.to_le_bytes());
            if rev != 0 {
                ready += 1;
            } else if let Some(w) = self.vfs.wait_on(fd) {
                waits.push(w);
            }
        }
        if let Err(e) = self.write_bytes(ptr, &fds) {
            return Flow::Ret(-e);
        }
        if ready > 0 || zero == Some(true) || timed_out {
            return Flow::Ret(ready);
        }
        self.block(Block::Poll { waits, timed: zero.is_some() })
    }

    fn pselect6(&mut self, a: [u64; 6]) -> Flow {
        use crate::vfs::{POLLERR, POLLHUP, POLLIN, POLLOUT};
        let n = a[0] as usize;
        if n > 1024 {
            return Flow::Ret(-EINVAL);
        }
        let words = n.div_ceil(64);
        let read_set = |s: &Self, p: u64| -> Result<Vec<u64>, i64> {
            if p == 0 {
                return Ok(vec![0; words]);
            }
            let b = s.read_bytes(p, words as u64 * 8)?;
            Ok(b.chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect())
        };
        let sets = (read_set(self, a[1]), read_set(self, a[2]), read_set(self, a[3]));
        let (Ok(rd), Ok(wr), Ok(ex)) = sets else { return Flow::Ret(-EFAULT) };
        let zero = match self.timeout_is_zero(a[4]) {
            Ok(z) => z,
            Err(e) => return Flow::Ret(-e),
        };
        let timed_out = std::mem::take(&mut self.threads[self.cur].timed_out);
        let (mut rd_out, mut wr_out) = (vec![0u64; words], vec![0u64; words]);
        let (mut ready, mut waits) = (0, Vec::new());
        for fd in 0..n {
            let (w, b) = (fd / 64, 1u64 << (fd % 64));
            let (want_r, want_w) = (rd[w] & b != 0, wr[w] & b != 0);
            if !want_r && !want_w && ex[w] & b == 0 {
                continue;
            }
            if self.vfs.fd(fd as i64).is_err() {
                return Flow::Ret(-EBADF);
            }
            let rev = self.vfs.poll(fd as i64, POLLIN | POLLOUT);
            let mut hit = false;
            if want_r && rev & (POLLIN | POLLHUP | POLLERR) != 0 {
                rd_out[w] |= b;
                ready += 1;
                hit = true;
            }
            if want_w && rev & (POLLOUT | POLLERR) != 0 {
                wr_out[w] |= b;
                ready += 1;
                hit = true;
            }
            if !hit {
                if let Some(pw) = self.vfs.wait_on(fd as i64) {
                    waits.push(pw);
                }
            }
        }
        if ready > 0 || zero == Some(true) || timed_out {
            // Only now overwrite the sets: a blocked call reruns from them.
            let words_out = |v: &[u64]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
            for (p, v) in [(a[1], &rd_out), (a[2], &wr_out), (a[3], &vec![0; words])] {
                if p != 0 {
                    if let Err(e) = self.write_bytes(p, &words_out(v)) {
                        return Flow::Ret(-e);
                    }
                }
            }
            return Flow::Ret(ready);
        }
        self.block(Block::Poll { waits, timed: zero.is_some() })
    }

    fn wait4(&mut self, a: [u64; 6]) -> Flow {
        const WNOHANG: u64 = 1;
        let want = a[0] as i32 as i64;
        // Process groups are not modeled: 0 and -pgid mean "any child".
        let want = if want <= 0 { -1 } else { want };
        let me = self.pid;
        let mine = |p: &Parked| p.ppid == me && (want < 0 || p.pid == want as u64);
        if !self.procs.iter().any(mine) {
            return Flow::Ret(-ECHILD);
        }
        let Some(k) = self.procs.iter().position(|p| mine(p) && p.ended.is_some()) else {
            return if a[2] & WNOHANG != 0 { Flow::Ret(0) } else { self.block(Block::Child(want)) };
        };
        let status = self.procs[k].ended.unwrap().wait_status();
        if a[1] != 0 {
            if let Err(e) = self.write_bytes(a[1], &status.to_le_bytes()) {
                return Flow::Ret(-e);
            }
        }
        if a[3] != 0 {
            let _ = self.write_bytes(a[3], &[0; 144]); // struct rusage
        }
        let p = self.procs.remove(k);
        self.retired_other += p.m.retired;
        Flow::Ret(p.pid as i64)
    }

    /// Read a NULL-terminated array of C strings (argv/envp).
    fn read_strv(&self, mut addr: u64) -> Result<Vec<String>, i64> {
        let mut v = Vec::new();
        if addr == 0 {
            return Ok(v);
        }
        loop {
            let p = self.m.mem.read(addr, 3).map_err(|_| EFAULT)?;
            if p == 0 {
                return Ok(v);
            }
            if v.len() >= 4096 {
                return Err(E2BIG);
            }
            v.push(self.read_cstr(p)?);
            addr += 8;
        }
    }

    fn execve(&mut self, a: [u64; 6]) -> Flow {
        match self.try_execve(a) {
            Ok(()) => Flow::Keep,
            Err(e) => Flow::Ret(-e),
        }
    }

    fn try_execve(&mut self, a: [u64; 6]) -> Result<(), i64> {
        let path = self.read_cstr(a[0])?;
        let mut argv = self.read_strv(a[1])?;
        let envp = self.read_strv(a[2])?;
        let gpath = self.vfs.resolve(AT_FDCWD, &path)?;
        let read = |vfs: &Vfs, g: &str| match vfs.stat_path(g) {
            Ok(st) if st.is_dir() => Err(EACCES),
            Ok(_) => vfs.read_file(g),
            Err(e) => Err(e),
        };
        let mut data = read(&self.vfs, &gpath)?;
        // "#!interpreter [arg]": run the interpreter on the script instead.
        if data.starts_with(b"#!") {
            let line = data[2..].split(|&b| b == b'\n').next().unwrap_or_default();
            let line = String::from_utf8_lossy(line).into_owned();
            let mut parts = line.trim().splitn(2, [' ', '\t']);
            let interp = parts.next().filter(|s| !s.is_empty()).ok_or(ENOEXEC)?.to_string();
            let mut new_argv = vec![interp.clone()];
            if let Some(arg) = parts.next().map(str::trim).filter(|s| !s.is_empty()) {
                new_argv.push(arg.to_string());
            }
            new_argv.push(path.clone());
            new_argv.extend(argv.into_iter().skip(1));
            argv = new_argv;
            let g = self.vfs.resolve(AT_FDCWD, &interp)?;
            data = read(&self.vfs, &g)?;
        }
        if !data.starts_with(b"\x7fELF") {
            return Err(ENOEXEC);
        }
        let args: Vec<&str> = argv.iter().map(String::as_str).collect();
        let env: Vec<&str> = envp.iter().map(String::as_str).collect();
        let root = self.vfs.root().map(|r| r.to_path_buf());
        let new = Process::from_elf(&data, &args, &env, self.m.mem.len(), root).map_err(|msg| {
            if self.trace {
                eprintln!("[strace {}] execve {gpath}: {msg}", self.tid());
            }
            ENOEXEC
        })?;
        // Point of no return: replace the address space and all threads.
        self.retired_other += self.m.retired;
        self.m = new.m;
        let mut thread = Thread::new(self.pid, self.m.cpu.clone(), 0, self.cur_mask());
        thread.pending = self.threads[self.cur].pending;
        self.threads = vec![thread];
        self.cur = 0;
        self.brk_start = new.brk_start;
        self.brk = new.brk;
        self.mmap_top = new.mmap_top;
        self.mmap_floor = new.mmap_floor;
        self.exe = gpath;
        self.vfs.close_on_exec();
        for act in &mut self.sigact {
            if act.caught() {
                *act = SigAct::default(); // caught signals reset; ignored ones stay ignored
            }
        }
        Ok(())
    }
}

fn name(n: u64) -> String {
    use nr::*;
    let s = match n {
        GETCWD => "getcwd",
        DUP => "dup",
        DUP3 => "dup3",
        FCNTL => "fcntl",
        PIPE2 => "pipe2",
        PSELECT6 => "pselect6",
        PPOLL => "ppoll",
        IOCTL => "ioctl",
        MKDIRAT => "mkdirat",
        UNLINKAT => "unlinkat",
        SYMLINKAT => "symlinkat",
        LINKAT => "linkat",
        RENAMEAT => "renameat",
        FTRUNCATE => "ftruncate",
        FACCESSAT => "faccessat",
        CHDIR => "chdir",
        OPENAT => "openat",
        CLOSE => "close",
        GETDENTS64 => "getdents64",
        LSEEK => "lseek",
        READ => "read",
        WRITE => "write",
        READV => "readv",
        WRITEV => "writev",
        PREAD64 => "pread64",
        PWRITE64 => "pwrite64",
        READLINKAT => "readlinkat",
        NEWFSTATAT => "newfstatat",
        FSTAT => "fstat",
        FSYNC => "fsync",
        EXIT => "exit",
        EXIT_GROUP => "exit_group",
        SET_TID_ADDRESS => "set_tid_address",
        FUTEX => "futex",
        SET_ROBUST_LIST => "set_robust_list",
        NANOSLEEP => "nanosleep",
        CLOCK_GETTIME => "clock_gettime",
        CLOCK_NANOSLEEP => "clock_nanosleep",
        SCHED_GETAFFINITY => "sched_getaffinity",
        SCHED_YIELD => "sched_yield",
        KILL => "kill",
        TKILL => "tkill",
        TGKILL => "tgkill",
        SIGALTSTACK => "sigaltstack",
        RT_SIGACTION => "rt_sigaction",
        RT_SIGSUSPEND => "rt_sigsuspend",
        RT_SIGPROCMASK => "rt_sigprocmask",
        RT_SIGPENDING => "rt_sigpending",
        RT_SIGRETURN => "rt_sigreturn",
        SETPGID => "setpgid",
        GETPGID => "getpgid",
        GETSID => "getsid",
        SETSID => "setsid",
        UMASK => "umask",
        UNAME => "uname",
        GETRLIMIT => "getrlimit",
        PRCTL => "prctl",
        GETPID => "getpid",
        GETPPID => "getppid",
        GETUID => "getuid",
        GETEUID => "geteuid",
        GETGID => "getgid",
        GETEGID => "getegid",
        GETTID => "gettid",
        SYSINFO => "sysinfo",
        BRK => "brk",
        MUNMAP => "munmap",
        CLONE => "clone",
        EXECVE => "execve",
        MMAP => "mmap",
        MPROTECT => "mprotect",
        MADVISE => "madvise",
        WAIT4 => "wait4",
        PRLIMIT64 => "prlimit64",
        RENAMEAT2 => "renameat2",
        GETRANDOM => "getrandom",
        MEMBARRIER => "membarrier",
        STATX => "statx",
        RSEQ => "rseq",
        FACCESSAT2 => "faccessat2",
        _ => return format!("syscall_{n}"),
    };
    s.to_string()
}
