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
use crate::vfs::{errno::*, Vfs, WriteTo, AT_FDCWD, O_CLOEXEC};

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
    pub const IOCTL: u64 = 29;
    pub const MKDIRAT: u64 = 34;
    pub const UNLINKAT: u64 = 35;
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
    pub const RT_SIGPROCMASK: u64 = 135;
    pub const UNAME: u64 = 160;
    pub const GETRLIMIT: u64 = 163;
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
    pub const CLONE_CHILD_SETTID: u64 = 0x1000000;
}

const PID: u64 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The guest called `exit_group` (or its last thread exited) with this status.
    Exited(i32),
    /// The guest was killed by this signal (`abort()` raises SIGABRT, 6).
    Signaled(i32),
    /// Every thread is blocked on a futex with no timeout.
    Deadlock,
    /// The guest stopped on BRK/HLT, or the instruction budget ran out.
    Stopped(Exit),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TState {
    Runnable,
    Futex { addr: u64, bitset: u32, timed: bool },
    Dead,
}

struct Thread {
    tid: u64,
    /// Saved registers. Stale for the running thread (its live state is `m.cpu`).
    cpu: Cpu,
    clear_tid: u64,
    state: TState,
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
}

/// A Linux process running on a [`Machine`].
pub struct Process {
    pub m: Machine,
    pub vfs: Vfs,
    threads: Vec<Thread>,
    cur: usize,
    next_tid: u64,
    brk_start: u64,
    brk: u64,
    /// Next free address below which `mmap` allocates (grows down).
    mmap_top: u64,
    mmap_floor: u64,
    rng: u64,
    started: Instant,
    exe: String,
    last_exit: i32,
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
            threads: vec![Thread { tid: PID, cpu, clear_tid: 0, state: TState::Runnable }],
            cur: 0,
            next_tid: PID + 1,
            brk_start,
            brk: brk_start,
            mmap_top: top.saturating_sub(STACK_SIZE).max(brk_start) & !(PAGE - 1),
            mmap_floor: brk_start + BRK_MAX,
            rng: 0x9e37_79b9_7f4a_7c15,
            started: Instant::now(),
            exe: String::new(),
            last_exit: 0,
            trace: false,
        }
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

    /// Switch to the next runnable thread after the current one (round-robin).
    /// Returns false if nothing can run.
    fn schedule(&mut self) -> bool {
        let n = self.threads.len();
        let pick = (1..=n).map(|k| (self.cur + k) % n).find(|&t| self.threads[t].state == TState::Runnable);
        let pick = pick.or_else(|| {
            // Nothing runnable: time out the first timed futex wait, if any.
            let t = (1..=n).map(|k| (self.cur + k) % n).find(|&t| matches!(self.threads[t].state, TState::Futex { timed: true, .. }))?;
            self.threads[t].state = TState::Runnable;
            self.set_ret(t, -ETIMEDOUT);
            Some(t)
        });
        match pick {
            Some(t) => {
                self.switch_to(t);
                true
            }
            None => false,
        }
    }

    fn live_threads(&self) -> usize {
        self.threads.iter().filter(|t| t.state != TState::Dead).count()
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
            let slice = if self.live_threads() > 1 { budget.min(SLICE) } else { budget };
            let start = self.m.retired;
            let exit = self.m.run(slice)?;
            budget = budget.saturating_sub(self.m.retired - start);
            match exit {
                Exit::Limit => {
                    self.schedule();
                }
                Exit::Svc(_) => {
                    let flow = self.syscall(out);
                    match flow {
                        Flow::Ret(r) => self.m.cpu.x[0] = r as u64,
                        Flow::Yield(r) => {
                            self.m.cpu.x[0] = r as u64;
                            self.schedule();
                        }
                        Flow::Switch => {
                            if !self.schedule() {
                                let _ = out.flush();
                                return Ok(if self.live_threads() == 0 {
                                    Outcome::Exited(self.last_exit)
                                } else {
                                    Outcome::Deadlock
                                });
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
                other => return Ok(Outcome::Stopped(other)),
            }
        }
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
            nr::EXIT_GROUP => Flow::Exit(a[0] as i32),
            nr::EXIT => {
                let t = self.cur;
                let clear = self.threads[t].clear_tid;
                if clear != 0 {
                    let _ = self.write_bytes(clear, &0u32.to_le_bytes());
                    self.futex_wake(clear, 1, u32::MAX);
                }
                self.threads[t].state = TState::Dead;
                self.last_exit = a[0] as i32;
                Flow::Switch
            }
            nr::WRITE => match self.read_bytes(a[1], a[2]) {
                Ok(buf) => Flow::Ret(self.write_out(a[0], &buf, out)),
                Err(e) => Flow::Ret(-e),
            },
            nr::WRITEV => r((|| {
                let mut total = 0;
                for (base, len) in self.iovecs(a[1], a[2])? {
                    let buf = self.read_bytes(base, len)?;
                    let w = self.write_out(a[0], &buf, out);
                    if w < 0 {
                        return Err(-w);
                    }
                    total += w;
                }
                Ok(total)
            })()),
            nr::PWRITE64 => r((|| {
                let buf = self.read_bytes(a[1], a[2])?;
                self.vfs.pwrite(fd, &buf, a[3]).map(|n| n as i64)
            })()),
            nr::READ => r((|| {
                let mut buf = vec![0; a[2].min(1 << 24) as usize];
                let k = self.vfs.read(fd, &mut buf)?;
                self.write_bytes(a[1], &buf[..k])?;
                Ok(k as i64)
            })()),
            nr::READV => r((|| {
                let mut total = 0;
                for (base, len) in self.iovecs(a[1], a[2])? {
                    let mut buf = vec![0; len.min(1 << 24) as usize];
                    let k = self.vfs.read(fd, &mut buf)?;
                    self.write_bytes(base, &buf[..k])?;
                    total += k as i64;
                    if k < buf.len() {
                        break;
                    }
                }
                Ok(total)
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
                4 => self.vfs.fd(fd).map(|_| 0),                                // F_SETFL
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
                    let g = self.vfs.resolve(fd, &path)?;
                    self.vfs.stat_path(&g)?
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
                if path != "/proc/self/exe" {
                    return Err(EINVAL); // no symlinks in the guest filesystem yet
                }
                let target = self.exe.clone().into_bytes();
                let k = target.len().min(a[3] as usize);
                self.write_bytes(a[2], &target[..k])?;
                Ok(k as i64)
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
            nr::GETPID => Flow::Ret(PID as i64),
            nr::GETTID => Flow::Ret(self.tid() as i64),
            nr::GETPPID => Flow::Ret(1),
            nr::GETUID | nr::GETEUID | nr::GETGID | nr::GETEGID => Flow::Ret(0),
            nr::SET_ROBUST_LIST | nr::RT_SIGACTION | nr::RT_SIGPROCMASK | nr::SIGALTSTACK | nr::PRCTL => Flow::Ret(0),
            nr::MPROTECT | nr::MADVISE => Flow::Ret(0),
            nr::SCHED_YIELD | nr::NANOSLEEP | nr::CLOCK_NANOSLEEP => Flow::Yield(0),
            nr::SCHED_GETAFFINITY => r(self.write_bytes(a[2], &1u64.to_le_bytes()).map(|_| 8)),
            nr::WAIT4 => Flow::Ret(-ECHILD),
            nr::KILL | nr::TKILL | nr::TGKILL => {
                let sig = if n == nr::TGKILL { a[2] } else { a[1] };
                if sig == 0 {
                    Flow::Ret(0)
                } else {
                    Flow::Signal(sig as i32) // no signal handlers yet: default action terminates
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
            nr::CLONE => self.clone_thread(a),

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
        if flags & CLONE_VM == 0 {
            return Flow::Ret(-ENOSYS); // fork needs a separate address space (later)
        }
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
        self.threads.push(Thread { tid, cpu, clear_tid, state: TState::Runnable });
        Flow::Ret(tid as i64)
    }
}

fn name(n: u64) -> String {
    use nr::*;
    let s = match n {
        GETCWD => "getcwd",
        DUP => "dup",
        DUP3 => "dup3",
        FCNTL => "fcntl",
        IOCTL => "ioctl",
        MKDIRAT => "mkdirat",
        UNLINKAT => "unlinkat",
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
        RT_SIGPROCMASK => "rt_sigprocmask",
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
