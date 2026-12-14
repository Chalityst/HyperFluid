//! Linux/AArch64 user-mode process emulation.
//!
//! Android apps are Linux processes, so emulating the syscall ABI (number in
//! X8, args in X0..X5, result in X0) lets HyperFluid run Android user-space
//! code directly, without emulating a kernel or devices.
//!
//! Guest address-space layout (one flat RAM region):
//!
//! ```text
//! RAM_BASE ... image ... brk heap -> ......... <- mmap area | stack (grows down) | RAM top
//! ```

use std::io::Write;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::elf::{self, LoadedElf};
use crate::machine::{Exit, Fault, Machine};
use crate::memory::Memory;

/// First guest address; everything below faults (catches NULL dereferences).
pub const RAM_BASE: u64 = 0x1_0000;
pub const DEFAULT_RAM: usize = 256 << 20;
pub const STACK_SIZE: u64 = 8 << 20;
/// Space reserved for `brk` growth.
pub const BRK_MAX: u64 = 64 << 20;
const PAGE: u64 = 4096;

mod nr {
    pub const GETCWD: u64 = 17;
    pub const IOCTL: u64 = 29;
    pub const FACCESSAT: u64 = 48;
    pub const OPENAT: u64 = 56;
    pub const CLOSE: u64 = 57;
    pub const READ: u64 = 63;
    pub const WRITE: u64 = 64;
    pub const WRITEV: u64 = 66;
    pub const READLINKAT: u64 = 78;
    pub const EXIT: u64 = 93;
    pub const EXIT_GROUP: u64 = 94;
    pub const SET_TID_ADDRESS: u64 = 96;
    pub const FUTEX: u64 = 98;
    pub const SET_ROBUST_LIST: u64 = 99;
    pub const CLOCK_GETTIME: u64 = 113;
    pub const SIGALTSTACK: u64 = 132;
    pub const RT_SIGACTION: u64 = 134;
    pub const RT_SIGPROCMASK: u64 = 135;
    pub const UNAME: u64 = 160;
    pub const GETPID: u64 = 172;
    pub const GETPPID: u64 = 173;
    pub const GETUID: u64 = 174;
    pub const GETEUID: u64 = 175;
    pub const GETGID: u64 = 176;
    pub const GETEGID: u64 = 177;
    pub const GETTID: u64 = 178;
    pub const BRK: u64 = 214;
    pub const MUNMAP: u64 = 215;
    pub const MMAP: u64 = 222;
    pub const MPROTECT: u64 = 226;
    pub const MADVISE: u64 = 233;
    pub const GETRANDOM: u64 = 278;
}

mod errno {
    pub const ENOENT: i64 = 2;
    pub const EBADF: i64 = 9;
    pub const ENOMEM: i64 = 12;
    pub const EFAULT: i64 = 14;
    pub const ENODEV: i64 = 19;
    pub const EINVAL: i64 = 22;
    pub const ENOTTY: i64 = 25;
    pub const ENOSYS: i64 = 38;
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

const PID: u64 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The guest called `exit`/`exit_group` with this status.
    Exited(i32),
    /// The guest stopped on BRK/HLT, or the instruction budget ran out.
    Stopped(Exit),
}

/// A single-threaded Linux process running on a [`Machine`].
pub struct Process {
    pub m: Machine,
    brk_start: u64,
    brk: u64,
    /// Next free address below which `mmap` allocates (grows down).
    mmap_top: u64,
    mmap_floor: u64,
    rng: u64,
    started: Instant,
    /// Print every syscall to stderr.
    pub trace: bool,
}

fn page_up(v: u64) -> u64 {
    (v + PAGE - 1) & !(PAGE - 1)
}

impl Process {
    fn with_layout(m: Machine, image_end: u64) -> Self {
        let top = m.mem.base() + m.mem.len() as u64;
        let brk_start = page_up(image_end);
        Self {
            m,
            brk_start,
            brk: brk_start,
            mmap_top: top.saturating_sub(STACK_SIZE).max(brk_start) & !(PAGE - 1),
            mmap_floor: brk_start + BRK_MAX,
            rng: 0x9e37_79b9_7f4a_7c15,
            started: Instant::now(),
            trace: false,
        }
    }

    /// Wrap a machine that already has code loaded (raw images, tests).
    /// The heap starts right after `image_end`; SP is left as the caller set it.
    pub fn from_machine(m: Machine, image_end: u64) -> Self {
        Self::with_layout(m, image_end)
    }

    /// Load a static AArch64 ELF executable and build its initial stack.
    pub fn from_elf(data: &[u8], args: &[&str], env: &[&str], ram: usize) -> Result<Self, String> {
        let mut m = Machine::new(Memory::new(RAM_BASE, ram));
        let e = elf::load(&mut m, data)?;
        if e.end + BRK_MAX + STACK_SIZE > RAM_BASE + ram as u64 {
            return Err("not enough guest RAM for image, heap and stack".into());
        }
        let mut p = Self::with_layout(m, e.end);
        p.setup_stack(&e, args, env).map_err(|a| format!("stack setup failed at {a:#x}"))?;
        p.m.cpu.pc = e.entry;
        Ok(p)
    }

    fn setup_stack(&mut self, e: &LoadedElf, args: &[&str], env: &[&str]) -> Result<(), u64> {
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
            (AT_BASE, 0),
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

    fn write_out(&self, fd: u64, addr: u64, len: u64, out: &mut dyn Write) -> i64 {
        if fd != 1 && fd != 2 {
            return -errno::EBADF;
        }
        match self.m.mem.slice(addr, len as usize) {
            Ok(buf) => {
                let _ = out.write_all(buf);
                len as i64
            }
            Err(_) => -errno::EFAULT,
        }
    }

    /// Run until the guest exits, stops, faults, or `budget` instructions retire.
    pub fn run(&mut self, out: &mut dyn Write, mut budget: u64) -> Result<Outcome, Fault> {
        loop {
            let start = self.m.retired;
            let exit = self.m.run(budget)?;
            budget = budget.saturating_sub(self.m.retired - start);
            let Exit::Svc(_) = exit else {
                return Ok(Outcome::Stopped(exit));
            };
            let n = self.m.cpu.x[8];
            let a: [u64; 6] = std::array::from_fn(|i| self.m.cpu.x[i]);
            if matches!(n, nr::EXIT | nr::EXIT_GROUP) {
                if self.trace {
                    eprintln!("[strace] exit({})", a[0] as i32);
                }
                let _ = out.flush();
                return Ok(Outcome::Exited(a[0] as i32));
            }
            let ret = self.syscall(n, a, out);
            if self.trace {
                eprintln!("[strace] {}({:#x}, {:#x}, {:#x}, {:#x}) = {ret}", name(n), a[0], a[1], a[2], a[3]);
            }
            self.m.cpu.x[0] = ret as u64;
        }
    }

    fn syscall(&mut self, n: u64, a: [u64; 6], out: &mut dyn Write) -> i64 {
        use errno::*;
        match n {
            nr::WRITE => self.write_out(a[0], a[1], a[2], out),
            nr::WRITEV => {
                let mut total = 0;
                for k in 0..a[2] {
                    let iov = a[1] + k * 16;
                    let (Ok(base), Ok(len)) = (self.m.mem.read(iov, 3), self.m.mem.read(iov + 8, 3)) else {
                        return -EFAULT;
                    };
                    let r = self.write_out(a[0], base, len, out);
                    if r < 0 {
                        return r;
                    }
                    total += r;
                }
                total
            }
            nr::READ => {
                if a[0] == 0 {
                    0 // stdin is at EOF
                } else {
                    -EBADF
                }
            }
            nr::CLOSE => 0,
            nr::IOCTL => -ENOTTY,
            nr::OPENAT | nr::FACCESSAT | nr::READLINKAT => -ENOENT,
            nr::GETCWD => match self.m.load(a[0], b"/\0") {
                Ok(()) if a[1] >= 2 => a[0] as i64,
                _ => -EFAULT,
            },
            nr::SET_TID_ADDRESS | nr::GETPID | nr::GETTID => PID as i64,
            nr::GETPPID => 1,
            nr::GETUID | nr::GETEUID | nr::GETGID | nr::GETEGID => 0,
            nr::FUTEX | nr::SET_ROBUST_LIST | nr::RT_SIGACTION | nr::RT_SIGPROCMASK | nr::SIGALTSTACK => 0,
            nr::MPROTECT | nr::MADVISE | nr::MUNMAP => 0,
            nr::CLOCK_GETTIME => {
                let d = if a[0] == 0 {
                    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
                } else {
                    self.started.elapsed()
                };
                let ok = self.m.load(a[1], &d.as_secs().to_le_bytes()).is_ok()
                    && self.m.load(a[1] + 8, &(d.subsec_nanos() as u64).to_le_bytes()).is_ok();
                if ok {
                    0
                } else {
                    -EFAULT
                }
            }
            nr::UNAME => {
                let mut buf = vec![0u8; 65 * 6];
                for (i, f) in ["Linux", "hyperfluid", "6.6.0-hyperfluid", "#1 SMP", "aarch64", ""].iter().enumerate() {
                    buf[i * 65..i * 65 + f.len()].copy_from_slice(f.as_bytes());
                }
                if self.m.load(a[0], &buf).is_ok() {
                    0
                } else {
                    -EFAULT
                }
            }
            nr::GETRANDOM => {
                let bytes: Vec<u8> = (0..a[1]).map(|_| self.next_random() as u8).collect();
                if self.m.load(a[0], &bytes).is_ok() {
                    a[1] as i64
                } else {
                    -EFAULT
                }
            }
            nr::BRK => {
                let want = a[0];
                if want >= self.brk_start && want <= self.brk_start + BRK_MAX {
                    if want > self.brk && self.zero(self.brk, want - self.brk).is_err() {
                        return self.brk as i64;
                    }
                    self.brk = want;
                }
                self.brk as i64
            }
            nr::MMAP => {
                const MAP_FIXED: u64 = 0x10;
                const MAP_ANONYMOUS: u64 = 0x20;
                let (addr, len, flags) = (a[0], page_up(a[1]), a[3]);
                if len == 0 {
                    return -EINVAL;
                }
                if flags & MAP_ANONYMOUS == 0 {
                    return -ENODEV; // file mappings come with the filesystem layer
                }
                let at = if flags & MAP_FIXED != 0 {
                    addr
                } else {
                    if self.mmap_top < self.mmap_floor + len {
                        return -ENOMEM;
                    }
                    self.mmap_top -= len;
                    self.mmap_top
                };
                match self.zero(at, len) {
                    Ok(()) => at as i64,
                    Err(_) => -ENOMEM,
                }
            }
            _ => -ENOSYS,
        }
    }
}

fn name(n: u64) -> String {
    let s = match n {
        nr::GETCWD => "getcwd",
        nr::IOCTL => "ioctl",
        nr::FACCESSAT => "faccessat",
        nr::OPENAT => "openat",
        nr::CLOSE => "close",
        nr::READ => "read",
        nr::WRITE => "write",
        nr::WRITEV => "writev",
        nr::READLINKAT => "readlinkat",
        nr::SET_TID_ADDRESS => "set_tid_address",
        nr::FUTEX => "futex",
        nr::SET_ROBUST_LIST => "set_robust_list",
        nr::CLOCK_GETTIME => "clock_gettime",
        nr::SIGALTSTACK => "sigaltstack",
        nr::RT_SIGACTION => "rt_sigaction",
        nr::RT_SIGPROCMASK => "rt_sigprocmask",
        nr::UNAME => "uname",
        nr::GETPID => "getpid",
        nr::GETPPID => "getppid",
        nr::GETUID => "getuid",
        nr::GETEUID => "geteuid",
        nr::GETGID => "getgid",
        nr::GETEGID => "getegid",
        nr::GETTID => "gettid",
        nr::BRK => "brk",
        nr::MUNMAP => "munmap",
        nr::MMAP => "mmap",
        nr::MPROTECT => "mprotect",
        nr::MADVISE => "madvise",
        nr::GETRANDOM => "getrandom",
        _ => return format!("syscall_{n}"),
    };
    s.to_string()
}
