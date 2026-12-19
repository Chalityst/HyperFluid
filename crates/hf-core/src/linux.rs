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
//! Time is virtual too: the clock advances [`NS_PER_INSN`] per guest
//! instruction, and jumps straight to the next deadline (a sleep, a
//! timeout, a timer) when every thread is waiting. Sleeping costs no real
//! time, and every run sees the same clock.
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

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::elf::{self, LoadedElf};
use crate::machine::{Cpu, Exit, Fault, Machine};
use crate::memory::{Memory, PROT_R, PROT_W};
use crate::signal::*;
use crate::ipc::{Clock, Wait};
use crate::vfs::{errno::*, Vfs, WriteTo, AT_FDCWD, O_CLOEXEC};

/// First guest address; everything below faults (catches NULL dereferences).
pub const RAM_BASE: u64 = 0x1_0000;
/// End of the user address space (48-bit virtual addresses, as on Linux).
pub const ADDR_TOP: u64 = 1 << 48;
/// The RAM size the guest is told about (`sysinfo`). Memory itself is only
/// limited by the host: pages exist once they are written.
pub const DEFAULT_RAM: usize = 4 << 30;
pub const STACK_SIZE: u64 = 8 << 20;
/// Space reserved for `brk` growth.
pub const BRK_MAX: u64 = 64 << 20;
const PAGE: u64 = 4096;
/// Instructions a thread runs before the scheduler switches to the next one.
pub const SLICE: u64 = 20_000;
/// Virtual nanoseconds per guest instruction (about HyperFluid's speed).
pub const NS_PER_INSN: u64 = 10;

mod nr {
    pub const EVENTFD2: u64 = 19;
    pub const EPOLL_CREATE1: u64 = 20;
    pub const EPOLL_CTL: u64 = 21;
    pub const EPOLL_PWAIT: u64 = 22;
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
    pub const STATFS: u64 = 43;
    pub const SETXATTR: u64 = 5;
    pub const UMOUNT2: u64 = 39;
    pub const MOUNT: u64 = 40;
    pub const PIVOT_ROOT: u64 = 41;
    pub const REBOOT: u64 = 142;
    pub const SIGNALFD4: u64 = 74;
    pub const BPF: u64 = 280;
    pub const FLOCK: u64 = 32;
    pub const GETRUSAGE: u64 = 165;
    pub const UNSHARE: u64 = 97;
    pub const WAITID: u64 = 95;
    pub const PERSONALITY: u64 = 92;
    pub const IOPRIO_SET: u64 = 30;
    pub const IOPRIO_GET: u64 = 31;
    pub const SETPRIORITY: u64 = 140;
    pub const GETPRIORITY: u64 = 141;
    pub const SETREGID: u64 = 143;
    pub const SETGID: u64 = 144;
    pub const SETREUID: u64 = 145;
    pub const SETUID: u64 = 146;
    pub const SETRESUID: u64 = 147;
    pub const GETRESUID: u64 = 148;
    pub const SETRESGID: u64 = 149;
    pub const GETRESGID: u64 = 150;
    pub const SETFSUID: u64 = 151;
    pub const SETFSGID: u64 = 152;
    pub const GETGROUPS: u64 = 158;
    pub const SETGROUPS: u64 = 159;
    pub const SETRLIMIT: u64 = 164;
    pub const SETNS: u64 = 268;
    pub const REMOVEXATTR_LAST: u64 = 16;
    pub const FCHMOD: u64 = 52;
    pub const FCHMODAT: u64 = 53;
    pub const FCHOWNAT: u64 = 54;
    pub const FCHOWN: u64 = 55;
    pub const CAPGET: u64 = 90;
    pub const CAPSET: u64 = 91;
    pub const FCHMODAT2: u64 = 452;
    pub const FSTATFS: u64 = 44;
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
    pub const TIMERFD_CREATE: u64 = 85;
    pub const TIMERFD_SETTIME: u64 = 86;
    pub const TIMERFD_GETTIME: u64 = 87;
    pub const EXIT: u64 = 93;
    pub const EXIT_GROUP: u64 = 94;
    pub const SET_TID_ADDRESS: u64 = 96;
    pub const FUTEX: u64 = 98;
    pub const SET_ROBUST_LIST: u64 = 99;
    pub const NANOSLEEP: u64 = 101;
    pub const GETITIMER: u64 = 102;
    pub const SETITIMER: u64 = 103;
    pub const CLOCK_GETTIME: u64 = 113;
    pub const CLOCK_GETRES: u64 = 114;
    pub const CLOCK_NANOSLEEP: u64 = 115;
    pub const GETTIMEOFDAY: u64 = 169;
    pub const SCHED_SETPARAM: u64 = 118;
    pub const SCHED_SETSCHEDULER: u64 = 119;
    pub const SCHED_GETSCHEDULER: u64 = 120;
    pub const SCHED_GETPARAM: u64 = 121;
    pub const SCHED_GETAFFINITY: u64 = 123;
    pub const SCHED_GET_PRIORITY_MAX: u64 = 125;
    pub const SCHED_GET_PRIORITY_MIN: u64 = 126;
    pub const SCHED_YIELD: u64 = 124;
    pub const KILL: u64 = 129;
    pub const TKILL: u64 = 130;
    pub const TGKILL: u64 = 131;
    pub const SIGALTSTACK: u64 = 132;
    pub const RT_SIGACTION: u64 = 134;
    pub const RT_SIGSUSPEND: u64 = 133;
    pub const RT_SIGPROCMASK: u64 = 135;
    pub const RT_SIGPENDING: u64 = 136;
    pub const RT_SIGTIMEDWAIT: u64 = 137;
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
    pub const SOCKET: u64 = 198;
    pub const SOCKETPAIR: u64 = 199;
    pub const BIND: u64 = 200;
    pub const LISTEN: u64 = 201;
    pub const ACCEPT: u64 = 202;
    pub const CONNECT: u64 = 203;
    pub const GETSOCKNAME: u64 = 204;
    pub const GETPEERNAME: u64 = 205;
    pub const SENDTO: u64 = 206;
    pub const RECVFROM: u64 = 207;
    pub const SETSOCKOPT: u64 = 208;
    pub const GETSOCKOPT: u64 = 209;
    pub const SHUTDOWN: u64 = 210;
    pub const SENDMSG: u64 = 211;
    pub const RECVMSG: u64 = 212;
    pub const BRK: u64 = 214;
    pub const MUNMAP: u64 = 215;
    pub const MREMAP: u64 = 216;
    pub const RT_TGSIGQUEUEINFO: u64 = 240;
    pub const CLONE: u64 = 220;
    pub const EXECVE: u64 = 221;
    pub const MMAP: u64 = 222;
    pub const MPROTECT: u64 = 226;
    pub const MADVISE: u64 = 233;
    pub const ACCEPT4: u64 = 242;
    pub const WAIT4: u64 = 260;
    pub const PRLIMIT64: u64 = 261;
    pub const RENAMEAT2: u64 = 276;
    pub const GETRANDOM: u64 = 278;
    pub const MEMBARRIER: u64 = 283;
    pub const STATX: u64 = 291;
    pub const RSEQ: u64 = 293;
    pub const MEMFD_CREATE: u64 = 279;
    pub const FACCESSAT2: u64 = 439;
    pub const EPOLL_PWAIT2: u64 = 441;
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
    pub const HWCAP_PMULL: u64 = 1 << 4;
    pub const HWCAP_CRC32: u64 = 1 << 7;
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
    /// A read or write on a pipe, socket, eventfd or timerfd.
    Io(Wait),
    /// `nanosleep` until this virtual time.
    Sleep(u64),
    /// `wait4` for a child: pid, or -1 for any.
    Child(i64),
    /// `rt_sigsuspend`: any caught signal.
    Signal,
    /// `rt_sigtimedwait`: a pending signal in the set, or the deadline.
    SigWait { set: u64, deadline: Option<u64> },
    /// `ppoll`/`pselect6`/`epoll_pwait`: any of these, or the deadline.
    Poll { waits: Vec<Wait>, deadline: Option<u64> },
}

#[derive(Clone)]
enum TState {
    Runnable,
    Futex { addr: u64, bitset: u32, deadline: Option<u64> },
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

/// A `struct msghdr`'s (base, len) iovecs and control bytes.
type Msg = (Vec<(u64, u64)>, Vec<u8>);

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
    /// Unmapped holes above `mmap_top`: start -> length.
    mmap_holes: BTreeMap<u64, u64>,
    exe: String,
    last_exit: i32,
    sigact: [SigAct; 65],
    sigpend: u64,
    alarm: Option<(u64, u64)>,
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
    /// Unmapped holes above `mmap_top`: start -> length.
    mmap_holes: BTreeMap<u64, u64>,
    exe: String,
    last_exit: i32,
    /// Signal actions, as set by `rt_sigaction`.
    sigact: [SigAct; 65],
    /// Signals sent to the process (any thread may take them).
    sigpend: u64,
    /// `setitimer(ITIMER_REAL)`: (deadline, interval) of the next SIGALRM.
    alarm: Option<(u64, u64)>,
    ended: Option<Term>,
    // ---- shared
    procs: Vec<Parked>,
    next_tid: u64,
    rng: u64,
    /// The virtual clock (shared with timers in every process's files).
    clock: Clock,
    /// CLOCK_REALTIME at virtual time 0.
    wall_base: u64,
    /// A process-ending result found while scheduling (an alarm killed the first process).
    halt: Option<Flow>,
    /// Instructions retired by processes no longer swapped in.
    retired_other: u64,
    /// Print every syscall to stderr.
    pub trace: bool,
    /// RAM size reported to the guest.
    ram: u64,
    /// Instructions the current thread has run in its slice, syscalls
    /// included: a thread that keeps making syscalls is still preempted.
    slice_used: u64,
}

/// The signal return trampoline (`mov x8, #139; svc #0`: rt_sigreturn),
/// in a read/execute page just below the stack. Linux provides it in the
/// vDSO; bionic on arm64 relies on it instead of passing `SA_RESTORER`.
const SIGTRAMP_CODE: [u32; 2] = [0xd280_1168, 0xd400_0001];

fn sigtramp_addr(m: &Machine) -> u64 {
    (m.mem.base() + m.mem.len() as u64).saturating_sub(STACK_SIZE + PAGE) & !(PAGE - 1)
}

/// The guest's filesystems, as `/proc/mounts` lists them: (source, mount
/// point, type, options).
const MOUNTS: &[(&str, &str, &str, &str)] = &[
    ("/dev/root", "/", "ext4", "ro,seclabel,relatime"),
    ("tmpfs", "/dev", "tmpfs", "rw,seclabel,nosuid,relatime,mode=755"),
    ("devpts", "/dev/pts", "devpts", "rw,seclabel,relatime,mode=600"),
    ("proc", "/proc", "proc", "rw,relatime"),
    ("sysfs", "/sys", "sysfs", "rw,seclabel,relatime"),
    ("selinuxfs", "/sys/fs/selinux", "selinuxfs", "rw,relatime"),
    ("tmpfs", "/apex", "tmpfs", "rw,seclabel,nosuid,nodev,noexec,relatime,mode=755"),
    ("tmpfs", "/linkerconfig", "tmpfs", "rw,seclabel,nosuid,nodev,noexec,relatime,mode=755"),
];

/// A file's SELinux label: with no policy loaded there are no real labels,
/// so programs get `<name>_exec` (the convention Android's policy uses) and
/// everything else `system_file`.
fn file_label(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or("");
    if path.contains("/bin/") && !name.is_empty() {
        let t: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
        format!("u:object_r:{t}_exec:s0")
    } else {
        "u:object_r:system_file:s0".into()
    }
}

/// selinuxfs `create`: "scon tcon class" -> the context of a new object.
/// A program labeled `X_exec` runs in domain `X` (Android's convention);
/// anything else inherits the creator's context.
fn selinux_create(req: &[u8]) -> Vec<u8> {
    let s = String::from_utf8_lossy(req);
    let mut it = s.split_whitespace();
    let (scon, tcon) = (it.next().unwrap_or("u:r:su:s0"), it.next().unwrap_or(""));
    let out = match tcon.strip_prefix("u:object_r:").and_then(|t| t.strip_suffix("_exec:s0")) {
        Some(domain) => format!("u:r:{domain}:s0"),
        None => scon.to_string(),
    };
    let mut b = out.into_bytes();
    b.push(0);
    b
}

/// The lowest address a mapping may have (`vm.mmap_min_addr`).
const MMAP_MIN_ADDR: u64 = 32768;

/// HyperFluid's board properties: added to the ODM partition's, which init
/// loads after the vendor partition's, so they override the device's.
const ODM_BUILD_PROP: &str = "/odm/etc/build.prop";
const ODM_PROPS: &str = "\
# HyperFluid board properties.
# The APEXes are already extracted under /apex: there are no loop or
# device-mapper devices to mount the .apex images with.
ro.apex.updatable=false
# /data is a plain host directory: no file-based encryption to unlock
# (vold would set this when mounting /data; zygote starts on it).
ro.crypto.state=unencrypted
# Graphics go to HyperFluid's host renderer through the goldfish pipe:
# the image's emulation GL driver, OpenGL ES 3.0, the display's density.
ro.hardware.egl=emulation
ro.opengles.version=196608
ro.sf.lcd_density=320
ro.boot.qemu.gltransport=pipe
";

/// Where SELinux's filesystem is "mounted" (see `proc_file`).
const SELINUXFS: &str = "/sys/fs/selinux";

fn page_up(v: u64) -> u64 {
    (v + PAGE - 1) & !(PAGE - 1)
}

impl Process {
    fn with_layout(mut m: Machine, image_end: u64, vfs: Vfs, ram: u64) -> Self {
        let brk_start = page_up(image_end);
        let tramp = sigtramp_addr(&m);
        if tramp >= brk_start + BRK_MAX {
            m.mem.map_anon(tramp, PAGE, crate::memory::PROT_R | crate::memory::PROT_X);
            let code: Vec<u8> = SIGTRAMP_CODE.iter().flat_map(|w| w.to_le_bytes()).collect();
            let _ = m.load(tramp, &code);
        }
        let cpu = m.cpu.clone();
        let clock = vfs.clock.clone(); // one clock for the scheduler and every timer
        Self {
            m,
            vfs,
            threads: vec![Thread::new(PID, cpu, 0, 0)],
            cur: 0,
            pid: PID,
            ppid: 1,
            brk_start,
            brk: brk_start,
            mmap_top: tramp.max(brk_start),
            mmap_floor: brk_start + BRK_MAX,
            mmap_holes: BTreeMap::new(),
            exe: String::new(),
            last_exit: 0,
            sigact: [SigAct::default(); 65],
            sigpend: 0,
            alarm: None,
            ended: None,
            procs: Vec::new(),
            next_tid: PID + 1,
            rng: 0x9e37_79b9_7f4a_7c15,
            clock,
            wall_base: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64),
            halt: None,
            retired_other: 0,
            trace: false,
            ram,
            slice_used: 0,
        }
    }

    /// `ps`: each running process's pid, program, instructions retired,
    /// how many of its threads can run, and where its last thread to run
    /// is (pc and return address).
    pub fn ps(&self) -> Vec<(u64, String, u64, usize, String)> {
        let runnable = |ts: &[Thread]| ts.iter().filter(|t| matches!(t.state, TState::Runnable)).count();
        let at = |m: &Machine| format!("{} <- {}", m.mem.symbolize(m.cpu.pc), m.mem.symbolize(m.cpu.x[30]));
        let mut v: Vec<_> = self.procs.iter().filter(|p| p.ended.is_none()).map(|p| (p.pid, p.exe.clone(), p.m.retired, runnable(&p.threads), at(&p.m))).collect();
        if self.ended.is_none() {
            v.push((self.pid, self.exe.clone(), self.m.retired, runnable(&self.threads), at(&self.m)));
        }
        v.sort();
        v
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
        std::mem::swap(&mut self.mmap_holes, &mut p.mmap_holes);
        std::mem::swap(&mut self.exe, &mut p.exe);
        std::mem::swap(&mut self.last_exit, &mut p.last_exit);
        std::mem::swap(&mut self.sigact, &mut p.sigact);
        std::mem::swap(&mut self.sigpend, &mut p.sigpend);
        std::mem::swap(&mut self.alarm, &mut p.alarm);
        std::mem::swap(&mut self.ended, &mut p.ended);
        self.m.switched_in();
        // Another thread may have written the reserved address: drop the reservation.
        self.m.cpu.excl = None;
    }

    /// Wrap a machine that already has code loaded (raw images, tests).
    /// The heap starts right after `image_end`; SP is left as the caller set it.
    pub fn from_machine(m: Machine, image_end: u64) -> Self {
        let ram = m.mem.len() as u64;
        Self::with_layout(m, image_end, Vfs::new(None), ram)
    }

    /// Load an AArch64 ELF executable and build its initial stack.
    ///
    /// `root` is the host directory used as the guest's `/`. A dynamically
    /// linked program's interpreter (e.g. `/system/bin/linker64`) is loaded
    /// from it; the interpreter then loads shared libraries itself.
    pub fn from_elf(data: &[u8], args: &[&str], env: &[&str], ram: usize, root: Option<PathBuf>) -> Result<Self, String> {
        Self::from_elf_in(data, args, env, ram, Vfs::new(root))
    }

    /// [`Process::from_elf`] with this file system (and its services).
    fn from_elf_in(data: &[u8], args: &[&str], env: &[&str], ram: usize, vfs: Vfs) -> Result<Self, String> {
        let mut m = Machine::new(Memory::empty(RAM_BASE, (ADDR_TOP - RAM_BASE) as usize));
        let e = elf::load(&mut m, data)?;
        m.mem.map_anon(ADDR_TOP - STACK_SIZE, STACK_SIZE, PROT_R | PROT_W);
        let mut p = Self::with_layout(m, e.end, vfs, ram as u64);
        p.exe = args.first().map_or("/proc/self/exe".into(), |a| crate::vfs::normalize("/", a));
        if p.exe == "/system/bin/init" {
            // Android's init: process 1, and it runs the property service
            // and starts logd itself, so HyperFluid's stand-ins step aside.
            p.pid = 1;
            p.ppid = 0;
            p.threads[0].tid = 1;
            p.vfs.props = None;
            p.vfs.logd = None;
        }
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
            p.m.mem.name(base, page_up(hi - lo), path, 0);
            interp_base = ie.bias;
            entry = ie.entry;
        }
        p.m.mem.name(e.start & !(PAGE - 1), page_up(e.end) - (e.start & !(PAGE - 1)), &p.exe.clone(), 0);
        p.m.mem.name(ADDR_TOP - STACK_SIZE, STACK_SIZE, "[stack]", 0);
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
        // As Linux lays them out: the argument strings, then the
        // environment's, one after another in order (programs such as
        // Android's zygote rewrite argv[0] over the whole block).
        let mut block = Vec::new();
        let mut at = Vec::new();
        for s in args.iter().chain(env) {
            at.push(block.len() as u64);
            block.extend_from_slice(s.as_bytes());
            block.push(0);
        }
        let start = push(&mut self.m, &block)?;
        let mut addrs = at.into_iter().map(|o| start + o);
        let argv: Vec<u64> = addrs.by_ref().take(args.len()).collect();
        let envp: Vec<u64> = addrs.collect();
        let mut cstr = |m: &mut Machine, s: &str| {
            let mut b = s.as_bytes().to_vec();
            b.push(0);
            push(m, &b)
        };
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
            (AT_HWCAP, HWCAP_FP | HWCAP_ASIMD | HWCAP_PMULL | HWCAP_CRC32),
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

    /// Address space for a new mapping: the highest hole that fits, else
    /// below everything mapped so far.
    fn alloc_mmap(&mut self, len: u64) -> Option<u64> {
        if let Some((&s, &l)) = self.mmap_holes.iter().rev().find(|(_, &l)| l >= len) {
            self.mmap_holes.remove(&s);
            if l > len {
                self.mmap_holes.insert(s, l - len);
            }
            return Some(s + l - len);
        }
        if self.mmap_top < self.mmap_floor + len {
            return None;
        }
        self.mmap_top -= len;
        Some(self.mmap_top)
    }

    /// `munmap`: the range becomes a hole (merged with its neighbours, and
    /// given back to the free space below `mmap_top` when it reaches it).
    fn free_mmap(&mut self, addr: u64, len: u64) {
        let (mut s, mut e) = (addr.max(self.mmap_top), addr.saturating_add(len));
        if s >= e {
            return;
        }
        let touching: Vec<(u64, u64)> = self.mmap_holes.range(..=e).filter(|(&hs, &hl)| hs + hl >= s).map(|(&a, &b)| (a, b)).collect();
        for (hs, hl) in touching {
            self.mmap_holes.remove(&hs);
            s = s.min(hs);
            e = e.max(hs + hl);
        }
        if s == self.mmap_top {
            self.mmap_top = e;
        } else {
            self.mmap_holes.insert(s, e - s);
        }
    }

    /// `MAP_FIXED`: the range is in use now, wherever it is.
    fn take_fixed(&mut self, addr: u64, len: u64) {
        let end = addr + len;
        if addr < self.mmap_top && end > self.mmap_floor {
            // Below everything mapped: lower the top, keeping the gap as a hole.
            let old = self.mmap_top;
            self.mmap_top = addr.max(self.mmap_floor);
            if end < old {
                self.free_mmap(end, old - end);
            }
        }
        let over: Vec<(u64, u64)> = self.mmap_holes.range(..end).filter(|(&hs, &hl)| hs + hl > addr).map(|(&a, &b)| (a, b)).collect();
        for (hs, hl) in over {
            self.mmap_holes.remove(&hs);
            if hs < addr {
                self.mmap_holes.insert(hs, addr - hs);
            }
            if hs + hl > end {
                self.mmap_holes.insert(end, hs + hl - end);
            }
        }
    }

    // ---------------------------------------------------------- guest memory helpers

    // Zero-length accesses always succeed, whatever the pointer (musl passes
    // `{NULL, 0}` iovecs, for example), as on Linux.
    fn read_bytes(&self, addr: u64, len: u64) -> Result<Vec<u8>, i64> {
        if len == 0 {
            return Ok(Vec::new());
        }
        self.m.mem.read_bytes(addr, len as usize).map_err(|_| EFAULT)
    }

    fn write_bytes(&mut self, addr: u64, data: &[u8]) -> Result<(), i64> {
        if data.is_empty() {
            return Ok(());
        }
        self.m.mem.write_bytes(addr, data).map_err(|_| EFAULT)
    }

    /// Store into guest memory whatever its permissions, as the kernel does
    /// when it fills read-only buffers (file mappings, binder deliveries).
    fn poke_bytes(&mut self, addr: u64, data: &[u8]) -> Result<(), i64> {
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
            Block::Io(w) => w.is_ready(),
            Block::Signal | Block::Sleep(_) | Block::SigWait { .. } => false,
            Block::Poll { waits, .. } => waits.iter().any(Wait::is_ready),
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

    /// Make every thread whose wait is over runnable: its syscall reruns,
    /// or returns a result (EINTR, ETIMEDOUT, 0 for a finished sleep).
    fn wake_ready(&mut self) {
        enum Wake {
            Rerun,
            /// Rerun, reporting that the timeout passed.
            RerunTimedOut,
            Ret(i64),
        }
        let now = self.clock.get();
        let due = |d: &Option<u64>| d.is_some_and(|d| now >= d);
        // None = the running process, Some(k) = parked process k.
        let mut ready = Vec::new();
        let all = std::iter::once((None, self.pid, &self.threads, self.sigpend, &self.sigact))
            .chain(self.procs.iter().enumerate().map(|(k, p)| (Some(k), p.pid, &p.threads, p.sigpend, &p.sigact)));
        for (k, pid, threads, sigpend, sigact) in all {
            for (t, th) in threads.iter().enumerate() {
                // A caught, unblocked signal interrupts any wait (SA_RESTART
                // reruns I/O and wait4 after the handler, as on Linux).
                // A wait that is already satisfied completes first (the
                // signal is then delivered on the way out), as on Linux.
                let sig = deliverable(th, sigpend, sigact);
                let wake = match (&th.state, sig) {
                    (TState::Blocked(b), _) if self.block_ready(pid, b) => Some(Wake::Rerun),
                    (TState::Blocked(Block::SigWait { set, .. }), _) if (th.pending | sigpend) & set != 0 => Some(Wake::Rerun),
                    (TState::Blocked(Block::SigWait { deadline, .. }), _) if due(deadline) => Some(Wake::Ret(-EAGAIN)),
                    (TState::Blocked(Block::Sleep(d)), _) if now >= *d => Some(Wake::Ret(0)),
                    (TState::Blocked(Block::Poll { deadline, .. }), _) if due(deadline) => Some(Wake::RerunTimedOut),
                    (TState::Futex { deadline, .. }, _) if due(deadline) => Some(Wake::Ret(-ETIMEDOUT)),
                    // Sleeps, polls and futex waits are never restarted.
                    (TState::Blocked(Block::Signal | Block::Sleep(_) | Block::Poll { .. }), Some(_)) | (TState::Futex { .. }, Some(_)) => {
                        Some(Wake::Ret(-EINTR))
                    }
                    (TState::Blocked(_), Some(s)) if sigact[s].flags & SA_RESTART != 0 => Some(Wake::Rerun),
                    (TState::Blocked(_), Some(_)) => Some(Wake::Ret(-EINTR)),
                    _ => None,
                };
                if let Some(w) = wake {
                    ready.push((k, t, w));
                }
            }
        }
        for (k, t, wake) in ready {
            let (m, threads, cur) = match k {
                None => (&mut self.m, &mut self.threads, self.cur),
                Some(k) => {
                    let p = &mut self.procs[k];
                    (&mut p.m, &mut p.threads, p.cur)
                }
            };
            let th = &mut threads[t];
            th.state = TState::Runnable;
            let cpu = if t == cur { &mut m.cpu } else { &mut th.cpu };
            match wake {
                Wake::Rerun => cpu.pc -= 4,
                Wake::RerunTimedOut => {
                    cpu.pc -= 4;
                    th.timed_out = true;
                }
                Wake::Ret(v) => cpu.x[0] = v as u64,
            }
        }
    }

    /// The earliest virtual time at which something waiting becomes ready
    /// by itself: a sleep, a timeout, an armed timer, an alarm.
    fn next_deadline(&self) -> Option<u64> {
        let all = std::iter::once((&self.threads, self.alarm)).chain(self.procs.iter().filter(|p| p.ended.is_none()).map(|p| (&p.threads, p.alarm)));
        let mut best: Option<u64> = None;
        let mut see = |d: Option<u64>| {
            if let Some(d) = d {
                best = Some(best.map_or(d, |b| b.min(d)));
            }
        };
        for (threads, alarm) in all {
            see(alarm.map(|a| a.0));
            for th in threads {
                match &th.state {
                    TState::Futex { deadline, .. } => see(*deadline),
                    TState::Blocked(Block::Sleep(d)) => see(Some(*d)),
                    TState::Blocked(Block::SigWait { deadline, .. }) => see(*deadline),
                    TState::Blocked(Block::Poll { waits, deadline }) => {
                        see(*deadline);
                        waits.iter().for_each(|w| see(w.ready.deadline()));
                    }
                    TState::Blocked(Block::Io(w)) => see(w.ready.deadline()),
                    _ => {}
                }
            }
        }
        best
    }

    /// Send SIGALRM to every process whose `setitimer` alarm is due.
    fn fire_alarms(&mut self) {
        let now = self.clock.get();
        let mut due = Vec::new();
        let step = |alarm: &mut Option<(u64, u64)>, pid: u64, due: &mut Vec<u64>| {
            if let Some((d, iv)) = *alarm {
                if now >= d {
                    due.push(pid);
                    *alarm = if iv > 0 { Some((d + iv * (1 + (now - d) / iv), iv)) } else { None };
                }
            }
        };
        step(&mut self.alarm, self.pid, &mut due);
        for p in self.procs.iter_mut().filter(|p| p.ended.is_none()) {
            step(&mut p.alarm, p.pid, &mut due);
        }
        for pid in due {
            if let f @ (Flow::Exit(_) | Flow::Signal(_)) = self.signal(pid, None, SIGALRM) {
                self.halt = Some(f);
            }
        }
    }

    /// Switch to the next runnable thread (round-robin over the running
    /// process's threads, then the other processes in pid order).
    /// Returns false if nothing can run.
    fn schedule(&mut self) -> bool {
        self.slice_used = 0;
        loop {
            self.fire_alarms();
            if self.halt.is_some() {
                return true; // the run loop ends the run
            }
            self.wake_ready();
            if self.pick_next() {
                return true;
            }
            // Everything waits: jump the clock to the next deadline.
            match self.next_deadline() {
                Some(d) if d > self.clock.get() => self.clock.set(d),
                _ => return false,
            }
        }
    }

    fn pick_next(&mut self) -> bool {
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
            } else {
                // A parent reading SIGCHLD from a signalfd (Android's init).
                let (code, status) = match how {
                    Term::Code(c) => (1, c), // CLD_EXITED
                    Term::Sig(s) => (2, s),  // CLD_KILLED
                };
                p.vfs.signalfd_post(SIGCHLD, code, self.pid as u32, status);
            }
        }
        for t in &mut self.threads {
            t.state = TState::Dead;
        }
        // Free its memory and close its files (pipe readers then see EOF).
        self.retired_other += self.m.retired;
        self.m = Machine::new(Memory::empty(RAM_BASE, 0));
        self.vfs = Vfs::with_clock(None, self.clock.clone());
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
        // A futex in shared memory: waiters in other processes too.
        if let Some(key) = self.m.mem.shared_key(addr) {
            for p in self.procs.iter_mut().filter(|p| p.ended.is_none()) {
                for t in 0..p.threads.len() {
                    if woken >= n {
                        return woken as i64;
                    }
                    if let TState::Futex { addr: a, bitset: b, .. } = p.threads[t].state {
                        if b & bitset != 0 && p.m.mem.shared_key(a) == Some(key) {
                            p.threads[t].state = TState::Runnable;
                            if t == p.cur {
                                p.m.cpu.x[0] = 0;
                            } else {
                                p.threads[t].cpu.x[0] = 0;
                            }
                            woken += 1;
                        }
                    }
                }
            }
        }
        woken as i64
    }

    /// Wake every thread waiting on a futex in shared memory (a property
    /// changed: `__system_property_wait` waiters recheck their serials;
    /// for anyone else it is an allowed spurious wakeup).
    fn wake_shared_futexes(&mut self) {
        for t in 0..self.threads.len() {
            if let TState::Futex { addr, .. } = self.threads[t].state {
                if self.m.mem.shared_key(addr).is_some() {
                    self.threads[t].state = TState::Runnable;
                    self.set_ret(t, 0);
                }
            }
        }
        for p in self.procs.iter_mut().filter(|p| p.ended.is_none()) {
            for t in 0..p.threads.len() {
                if let TState::Futex { addr, .. } = p.threads[t].state {
                    if p.m.mem.shared_key(addr).is_some() {
                        p.threads[t].state = TState::Runnable;
                        if t == p.cur {
                            p.m.cpu.x[0] = 0;
                        } else {
                            p.threads[t].cpu.x[0] = 0;
                        }
                    }
                }
            }
        }
    }

    // ---------------------------------------------------------- main loop

    /// Run until the guest exits, stops, faults, or `budget` instructions retire.
    pub fn run(&mut self, out: &mut dyn Write, mut budget: u64) -> Result<Outcome, Fault> {
        loop {
            if budget == 0 {
                return Ok(Outcome::Stopped(Exit::Limit));
            }
            if let Some(f) = self.halt.take() {
                let _ = out.flush();
                return Ok(match f {
                    Flow::Exit(c) => Outcome::Exited(c),
                    Flow::Signal(s) => Outcome::Signaled(s),
                    _ => unreachable!(),
                });
            }
            // Pending signals are delivered before the thread runs on.
            let flow = match self.take_signal() {
                Some(flow) => flow,
                None => {
                    // Slices also let timers and alarms fire on time.
                    let start = self.m.retired;
                    let res = self.m.run(budget.min(SLICE - self.slice_used.min(SLICE - 1)));
                    let ran = self.m.retired - start;
                    self.slice_used += ran;
                    budget = budget.saturating_sub(ran);
                    self.clock.set(self.clock.get() + ran * NS_PER_INSN);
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
            if self.slice_used >= SLICE && matches!(flow, Flow::Ret(_) | Flow::Keep) {
                // The slice ran out across syscalls: let others run.
                if let Flow::Ret(r) = flow {
                    self.m.cpu.x[0] = r as u64;
                }
                self.schedule();
                continue;
            }
            match flow {
                Flow::Ret(r) => self.m.cpu.x[0] = r as u64,
                Flow::Keep => {}
                Flow::Yield(r) => {
                    self.m.cpu.x[0] = r as u64;
                    self.schedule();
                }
                Flow::Switch => {
                    if !self.schedule() && self.halt.is_none() {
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
        if act.flags & SA_RESTORER == 0 {
            self.m.cpu.x[30] = sigtramp_addr(&self.m);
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
        if self.trace || std::env::var_os("HF_FAULTS").is_some() {
            eprintln!("[strace {}] fault in {}: {f}", self.tid(), self.exe);
            self.backtrace("fault");
        }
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
        // Android's property service and log daemon answer between syscalls.
        if let Some(l) = &self.vfs.logd {
            l.borrow_mut().serve();
        }
        if let Some(p) = self.vfs.props.clone() {
            if p.borrow_mut().serve() {
                self.wake_shared_futexes();
            }
        }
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
        let fd = a[0] as i32 as i64; // descriptors are C ints (AT_FDCWD may come zero-extended)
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
                    self.io_result(fd, w, 0, true)
                }
                Err(e) => Flow::Ret(-e),
            },
            nr::WRITEV => {
                let iov = match self.iovecs(a[1], a[2]) {
                    Ok(v) => v,
                    Err(e) => return Flow::Ret(-e),
                };
                // One write of everything: a datagram or packet socket must
                // get the iovecs as a single message (liblog's packets).
                let mut buf = Vec::new();
                for (base, len) in iov {
                    match self.read_bytes(base, len) {
                        Ok(b) => buf.extend(b),
                        Err(e) => return Flow::Ret(-e),
                    }
                }
                let w = self.write_out(a[0], &buf, out);
                if w < 0 {
                    return self.io_result(fd, w, 0, true);
                }
                Flow::Ret(w)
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
                self.io_result(fd, res.unwrap_or_else(|e| -e), 0, false)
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
                    Err(e) => self.io_result(fd, -e, total, false),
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
                if self.trace {
                    eprintln!("[strace {}]   path {path:?}", self.tid());
                }
                let g = self.exe_path(self.vfs.resolve(fd, &path)?);
                if g.starts_with("/proc/") && g.contains("/attr/") && a[2] & 3 != 0 {
                    // Setting a SELinux context (exec, fscreate, ...): accepted, not kept.
                    return self.vfs.open(AT_FDCWD, "/dev/null", a[2]);
                }
                if g == format!("{SELINUXFS}/create") {
                    return self.vfs.open_txn(&g, selinux_create, a[2]);
                }
                if g == format!("{SELINUXFS}/context") {
                    // security_check_context: every context is valid (echoed back).
                    return self.vfs.open_txn(&g, |req| req.to_vec(), a[2]);
                }
                if g == format!("{SELINUXFS}/access") {
                    // security_compute_av: allowed, decided, auditallow,
                    // auditdeny, seqno, flags; all allowed (permissive).
                    return self.vfs.open_txn(&g, |_| b"ffffffff ffffffff 0 ffffffff 1 0\0".to_vec(), a[2]);
                }
                if let (Some(root), Some((dir, "cgroup.procs" | "tasks"))) = (crate::cgroup::root_of(&g), g.rsplit_once('/')) {
                    // Group membership, kept for real (see crate::cgroup).
                    self.vfs.stat_path(dir)?;
                    if a[2] & 3 != 0 {
                        return self.vfs.open_cgroup_procs(&g, root, dir, self.pid, a[2]);
                    }
                    let mut live: Vec<u64> = self.procs.iter().filter(|p| p.ended.is_none()).map(|p| p.pid).collect();
                    live.push(self.pid);
                    live.sort();
                    let list: String = self.vfs.cgroups.borrow().in_group(root, dir, &live).iter().map(|p| format!("{p}\n")).collect();
                    return self.vfs.open_bytes(&g, list.as_bytes(), a[2]);
                }
                if let Some(data) = self.proc_file(&g) {
                    return self.vfs.open_bytes(&g, &data, a[2]);
                }
                if let Some(names) = self.proc_dir(&g) {
                    return self.vfs.open_listing(&g, names, a[2]);
                }
                self.vfs.open(AT_FDCWD, &g, a[2])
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
                1031 | 1032 => self.vfs.fd(fd).map(|_| crate::ipc::PIPE_CAP as i64), // F_SETPIPE_SZ, F_GETPIPE_SZ (fixed)
                1033 => self.vfs.seals(fd, Some(a[2] as u32)).map(|_| 0),       // F_ADD_SEALS
                1034 => self.vfs.seals(fd, None),                                 // F_GET_SEALS
                4 => self.vfs.set_status_flags(fd, a[2]).map(|_| 0),           // F_SETFL
                _ => Err(EINVAL),
            }),
            nr::IOCTL if self.vfs.is_binder(fd) => self.binder_ioctl(fd, a[1], a[2]),
            nr::IOCTL => r(match a[1] {
                0x541b => self.vfs.pending(fd).and_then(|n| self.write_bytes(a[2], &(n as i32).to_le_bytes())).map(|_| 0), // FIONREAD
                0x5421 => (|| {
                    // FIONBIO
                    let on = self.read_u32(a[2])? != 0;
                    let fl = self.vfs.fd(fd)?.flags;
                    self.vfs.set_status_flags(fd, if on { fl | crate::vfs::O_NONBLOCK } else { fl & !crate::vfs::O_NONBLOCK })?;
                    Ok(0)
                })(),
                n if (n & 0xff00) == 0x7700 && self.vfs.fd(fd).is_ok_and(|f| f.path == "/dev/ashmem") => self.ashmem_ioctl(fd, n, a[2]),
                n if (n & 0xff00) == 0x4700 && self.vfs.addr_space(fd).is_ok() => self.addr_space_ioctl(fd, n, a[2]),
                n if matches!(n & 0xff00, 0x4000 | 0x3e00) && self.vfs.is_sync(fd) => self.sync_ioctl(n, a[2]),
                _ => self.vfs.fd(fd).and(Err(ENOTTY)),
            }),
            nr::MEMFD_CREATE => r(self.read_cstr(a[0]).and_then(|name| self.vfs.memfd(&name, a[1]))),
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
                    if self.proc_dir(&g).is_some() {
                        crate::vfs::Vfs::dir_stat(&g)
                    } else if a[3] & AT_SYMLINK_NOFOLLOW != 0 && self.proc_link(&g).is_none() {
                        self.vfs.lstat_path(&g)?
                    } else {
                        self.vfs.stat_path(&self.exe_path(g))?
                    }
                };
                self.write_bytes(a[2], &st.to_bytes()).map(|_| 0)
            })()),
            nr::FACCESSAT | nr::FACCESSAT2 => r((|| {
                let path = self.read_cstr(a[1])?;
                let g = self.exe_path(self.vfs.resolve(fd, &path)?);
                if (g == ODM_BUILD_PROP && self.vfs.root.is_some()) || ((g.starts_with("/proc/") || g.starts_with(SELINUXFS)) && self.proc_file(&g).is_some()) {
                    return Ok(0); // a generated file
                }
                self.vfs.stat_path(&g).map(|_| 0)
            })()),
            nr::READLINKAT => r((|| {
                let path = self.read_cstr(a[1])?;
                let target = if let Some(t) = self.proc_link(&path) {
                    t?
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
            nr::RT_SIGTIMEDWAIT => {
                // Take a pending signal of the set (without running its
                // handler), or wait for one.
                let set = match self.m.mem.read(a[0], 3) {
                    Ok(s) => s & !UNBLOCKABLE,
                    Err(_) => return Flow::Ret(-EFAULT),
                };
                let th = &self.threads[self.cur];
                let pend = (th.pending | self.sigpend) & set;
                if pend != 0 {
                    let sig = pend.trailing_zeros() as usize + 1;
                    if self.threads[self.cur].pending & bit(sig) != 0 {
                        self.threads[self.cur].pending &= !bit(sig);
                    } else {
                        self.sigpend &= !bit(sig);
                    }
                    if a[1] != 0 {
                        let mut info = [0u8; 128];
                        info[0..4].copy_from_slice(&(sig as u32).to_le_bytes());
                        if let Err(e) = self.write_bytes(a[1], &info) {
                            return Flow::Ret(-e);
                        }
                    }
                    return Flow::Ret(sig as i64);
                }
                match self.read_timespec(a[2]) {
                    Ok(Some(0)) => Flow::Ret(-EAGAIN),
                    Ok(t) => {
                        let deadline = t.map(|ns| self.clock.get().saturating_add(ns));
                        self.block(Block::SigWait { set, deadline })
                    }
                    Err(e) => Flow::Ret(-e),
                }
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
            nr::PRCTL => Flow::Ret(match a[0] {
                55 => 0, // PR_SET_TAGGED_ADDR_CTRL: tagged pointers are always accepted
                56 => 1, // PR_GET_TAGGED_ADDR_CTRL: PR_TAGGED_ADDR_ENABLE
                // Capabilities: root holds all of them, 0..=CAP_LAST_CAP (40).
                23 => if a[1] <= 40 { 1 } else { -EINVAL }, // PR_CAPBSET_READ
                24 => if a[1] <= 40 { 0 } else { -EINVAL }, // PR_CAPBSET_DROP
                47 => match a[1] {
                    1 => if a[2] <= 40 { 0 } else { -EINVAL }, // PR_CAP_AMBIENT_IS_SET
                    _ => 0,
                },
                _ => 0,
            }),
            nr::SET_ROBUST_LIST => Flow::Ret(0),
            nr::MPROTECT => {
                let (addr, len) = (a[0] & crate::memory::TAG_MASK, page_up(a[1]));
                if addr % PAGE != 0 {
                    return Flow::Ret(-EINVAL);
                }
                Flow::Ret(if self.m.mem.protect(addr, len, (a[2] & 7) as u8) { 0 } else { -ENOMEM })
            }
            nr::MADVISE => {
                const MADV_DONTNEED: u64 = 4;
                if a[2] == MADV_DONTNEED {
                    self.m.mem.discard(a[0] & crate::memory::TAG_MASK & !(PAGE - 1), page_up(a[1]));
                }
                Flow::Ret(0)
            }
            nr::SCHED_YIELD => Flow::Yield(0),
            nr::NANOSLEEP => self.sleep(1, false, a[0]),
            nr::CLOCK_NANOSLEEP => self.sleep(a[0], a[1] & 1 != 0, a[2]), // TIMER_ABSTIME
            nr::GETTIMEOFDAY => r((|| {
                if a[0] != 0 {
                    let ns = self.clock_ns(0);
                    let mut b = (ns / 1_000_000_000).to_le_bytes().to_vec();
                    b.extend((ns % 1_000_000_000 / 1000).to_le_bytes());
                    self.write_bytes(a[0], &b)?;
                }
                Ok(0)
            })()),
            nr::CLOCK_GETRES => r(if a[1] != 0 { self.write_timespec(a[1], 1).map(|_| 0) } else { Ok(0) }),
            nr::GETITIMER | nr::SETITIMER => r((|| {
                // Only ITIMER_REAL (SIGALRM). struct itimerval: interval, value (timevals).
                let (which, new, old) = if n == nr::GETITIMER { (a[0], 0, a[1]) } else { (a[0], a[1], a[2]) };
                if which != 0 {
                    return Err(EINVAL);
                }
                let now = self.clock.get();
                let tv = |b: &[u8]| u64::from_le_bytes(b[0..8].try_into().unwrap()) * 1_000_000_000 + u64::from_le_bytes(b[8..16].try_into().unwrap()) * 1000;
                let prev = self.alarm;
                if new != 0 {
                    let b = self.read_bytes(new, 32)?;
                    let (interval, value) = (tv(&b[0..16]), tv(&b[16..32]));
                    self.alarm = (value > 0).then_some((now.saturating_add(value), interval));
                }
                if old != 0 {
                    let (iv, left) = prev.map_or((0, 0), |(d, iv)| (iv, d.saturating_sub(now)));
                    let mut b = Vec::new();
                    for ns in [iv, left] {
                        b.extend((ns / 1_000_000_000).to_le_bytes());
                        b.extend((ns % 1_000_000_000 / 1000).to_le_bytes());
                    }
                    self.write_bytes(old, &b)?;
                }
                Ok(0)
            })()),
            // One policy (SCHED_OTHER, priority 0) for every thread.
            nr::SCHED_GETSCHEDULER | nr::SCHED_SETSCHEDULER | nr::SCHED_SETPARAM => Flow::Ret(0),
            nr::SCHED_GETPARAM => r(self.write_bytes(a[1], &0i32.to_le_bytes()).map(|_| 0)),
            nr::SCHED_GET_PRIORITY_MAX | nr::SCHED_GET_PRIORITY_MIN => Flow::Ret(if a[0] == 1 || a[0] == 2 { if n == nr::SCHED_GET_PRIORITY_MAX { 99 } else { 1 } } else { 0 }),
            // The host keeps no Linux modes or owners: these only check
            // that the file exists (everything runs as root).
            nr::FCHMOD | nr::FCHOWN => r(self.vfs.fd(fd).map(|_| 0)),
            nr::FCHMODAT | nr::FCHMODAT2 | nr::FCHOWNAT => r((|| {
                let path = self.read_cstr(a[1])?;
                if path.is_empty() {
                    return self.vfs.fd(fd).map(|_| 0); // AT_EMPTY_PATH
                }
                let g = self.vfs.resolve(fd, &path)?;
                self.vfs.lstat_path(&g).map(|_| 0)
            })()),
            nr::CAPGET => r((|| {
                // Version 3 header; root's capabilities: everything.
                self.write_bytes(a[0], &0x2008_0522u32.to_le_bytes())?;
                if a[1] != 0 {
                    let all = [u32::MAX; 6]; // (effective, permitted, inheritable) x 2
                    let b: Vec<u8> = all.iter().flat_map(|w| w.to_le_bytes()).collect();
                    self.write_bytes(a[1], &b)?;
                }
                Ok(0)
            })()),
            nr::CAPSET => Flow::Ret(0),
            // Extended attributes (SELinux labels): accepted and not kept;
            // reads find none (ENODATA), as with no policy loaded.
            nr::SETXATTR..=nr::REMOVEXATTR_LAST => r((|| match n - nr::SETXATTR {
                0..=2 => Ok(0), // set
                3..=5 => {
                    // get: only the SELinux label exists (see `file_label`).
                    if self.read_cstr(a[1])? != "security.selinux" {
                        return Err(61); // ENODATA
                    }
                    let path = if n - nr::SETXATTR == 5 { self.vfs.fd(fd)?.path.clone() } else { self.vfs.resolve(AT_FDCWD, &self.read_cstr(a[0])?)? };
                    let mut label = file_label(&path).into_bytes();
                    label.push(0);
                    if a[3] != 0 {
                        if (a[3] as usize) < label.len() {
                            return Err(34); // ERANGE
                        }
                        self.write_bytes(a[2], &label)?;
                    }
                    Ok(label.len() as i64)
                }
                6..=8 => Ok(0), // list: empty
                _ => Err(61),   // remove: ENODATA
            })()),
            // Filesystems are what the guest root holds: mounting (tmpfs
            // over /apex, cgroups, ...) is accepted and changes nothing.
            nr::MOUNT => {
                // Not modeled, except that a cgroup hierarchy's root gets
                // its control files.
                if let Ok(target) = self.read_cstr(a[1]) {
                    self.vfs.cgroup_mounted(&target);
                }
                Flow::Ret(0)
            }
            nr::UMOUNT2 | nr::PIVOT_ROOT => Flow::Ret(0),
            // Namespaces: there is one of each, so entering or leaving is a no-op.
            nr::UNSHARE | nr::SETNS => Flow::Ret(0),
            nr::WAITID => self.waitid(a),
            // Users, groups, limits, priorities: everything runs as root
            // with no limits, so changes are accepted and not kept.
            nr::SETREGID | nr::SETGID | nr::SETREUID | nr::SETUID | nr::SETRESUID | nr::SETRESGID | nr::SETGROUPS => Flow::Ret(0),
            nr::SETFSUID | nr::SETFSGID | nr::GETGROUPS | nr::SETRLIMIT | nr::SETPRIORITY | nr::IOPRIO_SET => Flow::Ret(0),
            nr::GETPRIORITY => Flow::Ret(20), // nice 0
            nr::IOPRIO_GET => Flow::Ret(4),   // best effort, level 4
            nr::PERSONALITY => Flow::Ret(0),  // PER_LINUX
            nr::GETRESUID | nr::GETRESGID => r((|| {
                for p in &a[..3] {
                    self.write_bytes(*p, &0u32.to_le_bytes())?;
                }
                Ok(0)
            })()),
            nr::BPF => r(self.bpf(a[0], a[1], a[2])),
            // Advisory locks always succeed: what they guard (iptables'
            // xtables.lock) has nothing to race on here.
            nr::FLOCK => r(self.vfs.fd(fd).map(|_| 0)),
            // One CPU runs every thread: a barrier across threads already
            // holds. QUERY reports the commands that are "supported".
            nr::MEMBARRIER => Flow::Ret(match a[0] {
                0 => 1 | 8 | 16 | 32 | 64, // GLOBAL, PRIVATE_EXPEDITED (+REGISTER), SYNC_CORE (+REGISTER)
                _ => 0,
            }),
            nr::GETRUSAGE => {
                // struct rusage: user and system time, the rest zero.
                let mut b = [0u8; 144];
                let ns = self.instructions() * NS_PER_INSN;
                b[0..8].copy_from_slice(&(ns / 1_000_000_000).to_le_bytes());
                b[8..16].copy_from_slice(&(ns % 1_000_000_000 / 1000).to_le_bytes());
                r(self.write_bytes(a[1], &b).map(|_| 0))
            }
            nr::SIGNALFD4 => r((|| {
                let mask = self.read_bytes(a[1], 8)?;
                let mask = u64::from_le_bytes(mask.try_into().unwrap()) & !(bit(SIGKILL) | bit(19)); // not SIGKILL/SIGSTOP
                self.vfs.signalfd(fd, mask, a[3])
            })()),
            nr::REBOOT => {
                // reboot(magic, magic2, cmd, arg): the device stops.
                let why = if a[3] != 0 { self.read_cstr(a[3]).unwrap_or_default() } else { String::new() };
                eprintln!("[hf] the guest asked to reboot/power off (cmd {:#x}) {why}", a[2]);
                Flow::Exit(0)
            }
            nr::STATFS | nr::FSTATFS => r((|| {
                let mut magic = 0xef53; // ext4
                if n == nr::STATFS {
                    let g = self.vfs.resolve(AT_FDCWD, &self.read_cstr(a[0])?)?;
                    if g == SELINUXFS {
                        magic = 0xf97c_ff8c; // SELINUX_MAGIC
                    } else {
                        self.vfs.stat_path(&g)?;
                    }
                } else {
                    self.vfs.fd(fd)?;
                }
                // struct statfs: a filesystem with room to spare.
                let mut s = [0u64; 15];
                s[0] = magic; // f_type
                s[1] = 4096; // f_bsize
                s[2] = 1 << 22; // f_blocks (16 GiB)
                s[3] = 1 << 21; // f_bfree
                s[4] = 1 << 21; // f_bavail
                s[5] = 1 << 20; // f_files
                s[6] = 1 << 19; // f_ffree
                s[8] = 255; // f_namelen
                s[9] = 4096; // f_frsize
                let b: Vec<u8> = s.iter().flat_map(|w| w.to_le_bytes()).collect();
                self.write_bytes(a[1], &b).map(|_| 0)
            })()),
            nr::SCHED_GETAFFINITY => r(self.write_bytes(a[2], &1u64.to_le_bytes()).map(|_| 8)),
            nr::WAIT4 => self.wait4(a),
            nr::PPOLL => self.ppoll(a),
            nr::EVENTFD2 => r(self.vfs.eventfd(a[0] & 0xffff_ffff, a[1])),
            nr::EPOLL_CREATE1 => r(self.vfs.epoll_create(a[0])),
            nr::EPOLL_CTL => r(self.epoll_ctl(a)),
            nr::EPOLL_PWAIT => {
                let ms = a[3] as i32;
                self.epoll_wait(a, (ms >= 0).then(|| ms as u64 * 1_000_000))
            }
            nr::EPOLL_PWAIT2 => match self.read_timespec(a[3]) {
                Ok(t) => self.epoll_wait(a, t),
                Err(e) => Flow::Ret(-e),
            },
            nr::TIMERFD_CREATE => r(match a[0] {
                0 | 8 => self.vfs.timerfd(Some(self.wall_base), a[1]), // REALTIME(_ALARM)
                1 | 7 | 9 => self.vfs.timerfd(None, a[1]),             // MONOTONIC, BOOTTIME(_ALARM)
                _ => Err(EINVAL),
            }),
            nr::TIMERFD_SETTIME | nr::TIMERFD_GETTIME => r(self.timerfd_time(n, a)),
            nr::SOCKET => r(match a[0] {
                1 => self.vfs.socket(a[1]), // AF_UNIX
                2 | 10 => self.vfs.inet(a[0], a[1]), // AF_INET, AF_INET6 (no network yet)
                16 => self.vfs.netlink(a[1]), // AF_NETLINK (inert)
                _ => Err(EAFNOSUPPORT),
            }),
            nr::SOCKETPAIR => r((|| {
                if a[0] != 1 {
                    return Err(EAFNOSUPPORT);
                }
                let (x, y) = self.vfs.socketpair(a[1])?;
                let mut b = (x as u32).to_le_bytes().to_vec();
                b.extend((y as u32).to_le_bytes());
                self.write_bytes(a[3], &b).map(|_| 0)
            })()),
            nr::BIND | nr::LISTEN | nr::CONNECT | nr::ACCEPT | nr::ACCEPT4 | nr::GETSOCKNAME | nr::GETPEERNAME | nr::SENDTO | nr::SENDMSG | nr::RECVFROM | nr::RECVMSG | nr::SHUTDOWN | nr::SETSOCKOPT | nr::GETSOCKOPT
                if self.vfs.inet_of(fd).is_some() =>
            {
                // Nothing ever arrives: a blocking accept or receive waits
                // (until a signal); a non-blocking one finds nothing.
                let waits = matches!(n, nr::ACCEPT | nr::ACCEPT4 | nr::RECVFROM | nr::RECVMSG);
                let nb = self.vfs.fd(fd).is_ok_and(|f| f.flags & crate::vfs::O_NONBLOCK != 0) || (n != nr::ACCEPT && n != nr::ACCEPT4 && a[3] & 0x40 != 0); // MSG_DONTWAIT
                if waits && !nb {
                    return self.block(Block::Poll { waits: Vec::new(), deadline: None });
                }
                r(self.inet_call(n, fd, a))
            }
            nr::BIND => r((|| {
                if self.read_bytes(a[1], 2)? == [16, 0] {
                    return self.vfs.fd(fd).map(|_| 0); // netlink: nothing to name
                }
                let name = self.read_sockaddr(a[1], a[2])?;
                self.vfs.bind(fd, &name).map(|_| 0)
            })()),
            nr::LISTEN => r((|| {
                let reg = self.vfs.sockets.clone();
                self.vfs.sock(fd)?.listen(&reg).map(|_| 0)
            })()),
            nr::CONNECT => r((|| {
                let name = self.read_sockaddr(a[1], a[2])?;
                let reg = self.vfs.sockets.clone();
                self.vfs.sock(fd)?.connect(&reg, &name).map(|_| 0)
            })()),
            nr::ACCEPT | nr::ACCEPT4 => match self.vfs.accept(fd, if n == nr::ACCEPT4 { a[3] } else { 0 }) {
                Ok((new, peer)) => r(self.write_sockaddr(a[1], a[2], peer.as_deref()).map(|_| new)),
                Err(e) => self.io_result(fd, -e, 0, false),
            },
            nr::GETSOCKNAME | nr::GETPEERNAME => r((|| {
                let s = self.vfs.sock(fd)?;
                let name = if n == nr::GETSOCKNAME {
                    s.name()
                } else {
                    match s {
                        crate::ipc::Sock::Connected { peer, .. } => peer.clone(),
                        _ => return Err(ENOTCONN),
                    }
                };
                self.write_sockaddr(a[1], a[2], name.as_deref()).map(|_| 0)
            })()),
            nr::SENDTO => match self.read_bytes(a[1], a[2]) {
                Ok(buf) => self.send(fd, &buf, Vec::new(), a[3], out),
                Err(e) => Flow::Ret(-e),
            },
            nr::SENDMSG => match self.read_msghdr(a[1]).and_then(|(iov, ctl)| Ok((self.gather(&iov)?, self.rights(&ctl)?))) {
                Ok((buf, fds)) => self.send(fd, &buf, fds, a[2], out),
                Err(e) => Flow::Ret(-e),
            },
            nr::RECVFROM => {
                let flow = self.recv(fd, a[2], a[3]);
                match flow {
                    Ok((data, _)) => {
                        let res = self.write_bytes(a[1], &data).and_then(|_| {
                            if a[4] != 0 {
                                let peer = self.peer_name(fd);
                                self.write_sockaddr(a[4], a[5], peer.as_deref())?;
                            }
                            Ok(data.len() as i64)
                        });
                        r(res)
                    }
                    Err(e) => self.io_result(fd, -e, 0, false),
                }
            }
            nr::RECVMSG => match self.read_msghdr(a[1]) {
                Ok((iov, ctl)) => {
                    let total: u64 = iov.iter().map(|v| v.1).sum();
                    match self.recv(fd, total, a[2]) {
                        Ok((data, fds)) => r(self.scatter(&iov, &data).and_then(|_| {
                            let (ctl_len, ctrunc) = self.put_rights(a[1], ctl.len(), fds, a[2] & 0x4000_0000 != 0)?; // MSG_CMSG_CLOEXEC
                            // No name (connected sockets).
                            self.write_bytes(a[1] + 8, &0u32.to_le_bytes())?;
                            self.write_bytes(a[1] + 40, &(ctl_len as u64).to_le_bytes())?;
                            self.write_bytes(a[1] + 48, &(if ctrunc { 8u32 } else { 0 }).to_le_bytes())?; // MSG_CTRUNC
                            Ok(data.len() as i64)
                        })),
                        Err(e) => self.io_result(fd, -e, 0, false),
                    }
                }
                Err(e) => Flow::Ret(-e),
            },
            nr::SHUTDOWN => r(self.vfs.sock(fd).and_then(|s| s.shutdown(a[1])).map(|_| 0)),
            nr::SETSOCKOPT => r(self.vfs.sock(fd).map(|_| 0)),
            nr::GETSOCKOPT => r(self.getsockopt(fd, a)),
            nr::PSELECT6 => self.pselect6(a),
            nr::EXECVE => self.execve(a),
            nr::KILL => {
                let (pid, sig) = (a[0] as i32 as i64, a[1] as usize);
                // 0 / negative = process group: every process is its own group here.
                let pid = if pid <= 0 { if pid < -1 { -pid as u64 } else { self.pid } } else { pid as u64 };
                self.signal(pid, None, sig)
            }
            nr::MREMAP => r(self.mremap(a)),
            nr::TKILL | nr::TGKILL | nr::RT_TGSIGQUEUEINFO => {
                let (tid, sig) = if n == nr::TKILL { (a[0], a[1] as usize) } else { (a[1], a[2] as usize) };
                let owner = if self.threads.iter().any(|t| t.tid == tid) {
                    Some(self.pid)
                } else {
                    self.procs.iter().find(|p| p.threads.iter().any(|t| t.tid == tid)).map(|p| p.pid)
                };
                if self.trace && sig == 6 && tid == self.tid() {
                    self.backtrace("abort");
                }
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
                b[0..8].copy_from_slice(&(self.clock.get() / 1_000_000_000).to_le_bytes()); // uptime
                b[32..40].copy_from_slice(&self.ram.to_le_bytes()); // totalram
                b[40..48].copy_from_slice(&((self.mmap_top - self.mmap_floor) / 2).to_le_bytes()); // freeram
                b[80..82].copy_from_slice(&(self.live_threads() as u16).to_le_bytes()); // procs
                b[104..108].copy_from_slice(&1u32.to_le_bytes()); // mem_unit
                self.write_bytes(a[0], &b).map(|_| 0)
            }),
            nr::CLOCK_GETTIME => {
                let ns = self.clock_ns(a[0]);
                r(self.write_timespec(a[1], ns).map(|_| 0))
            }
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
                    let (old_end, new_end) = (page_up(self.brk), page_up(want));
                    if new_end > old_end {
                        self.m.mem.map_anon(old_end, new_end - old_end, PROT_R | PROT_W);
                    } else if new_end < old_end {
                        self.m.mem.unmap(new_end, old_end - new_end);
                    }
                    if want < self.brk && want < new_end {
                        // Memory given back reads as zero when it returns.
                        let _ = self.poke_bytes(want, &vec![0; (new_end - want) as usize]);
                    }
                    self.brk = want;
                }
                Flow::Ret(self.brk as i64)
            }
            nr::MMAP => r(self.mmap(a)),
            nr::MUNMAP => {
                let (addr, len) = (a[0] & crate::memory::TAG_MASK, page_up(a[1]));
                if addr % PAGE != 0 || len == 0 {
                    return Flow::Ret(-EINVAL);
                }
                self.m.mem.unmap(addr, len);
                self.free_mmap(addr, len);
                Flow::Ret(0)
            }
            nr::STATX | nr::RSEQ => Flow::Ret(-ENOSYS),
            _ => Flow::Ret(-ENOSYS),
        }
    }

    fn mmap(&mut self, a: [u64; 6]) -> Result<i64, i64> {
        const MAP_FIXED: u64 = 0x10;
        const MAP_ANONYMOUS: u64 = 0x20;
        let (addr, len, flags, fd, off) = (a[0] & crate::memory::TAG_MASK, page_up(a[1]), a[3], a[4] as i64, a[5]);
        let prot = (a[2] & 7) as u8;
        if len == 0 || off % PAGE != 0 {
            return Err(EINVAL);
        }
        let at = if flags & MAP_FIXED != 0 {
            if addr % PAGE != 0 {
                return Err(EINVAL);
            }
            self.take_fixed(addr, len);
            addr
        } else if addr != 0 && addr % PAGE == 0 && addr >= MMAP_MIN_ADDR && addr.checked_add(len).is_some_and(|e| e <= ADDR_TOP) && self.m.mem.is_free(addr, len) {
            // A hint for a free range is honored, as on Linux (ART maps its
            // boot image at the address it was compiled for).
            self.take_fixed(addr, len);
            addr
        } else {
            self.alloc_mmap(len).ok_or(ENOMEM)?
        };
        if flags & MAP_ANONYMOUS == 0 {
            if let Ok(crate::bpf::Obj::Map(m)) = self.vfs.bpf_obj(fd) {
                // A ring buffer: its consumer and producer pages, then data.
                let ring = m.borrow().ring.clone().ok_or(EINVAL)?;
                if off + len > ring.borrow().len() as u64 + page_up(ring.borrow().len() as u64) {
                    return Err(EINVAL);
                }
                self.m.mem.map_shared(at, len, prot, ring, off);
                return Ok(at as i64);
            }
        }
        if flags & MAP_ANONYMOUS == 0 {
            if let Ok(s) = self.vfs.addr_space(fd) {
                // A block of the address space device, by its offset.
                let (obj, at_off) = s.borrow().block(off).ok_or(EINVAL)?;
                self.m.mem.map_shared(at, len, prot, obj, at_off);
                return Ok(at as i64);
            }
        }
        if flags & MAP_ANONYMOUS == 0 && self.vfs.is_binder(fd) {
            // The binder receive area: the driver copies transactions in.
            let b = self.vfs.binder(fd)?;
            b.ctx.set_buffer(b.proc, at, len)?;
            self.m.mem.map_anon(at, len, prot);
            return Ok(at as i64);
        }
        let shared = matches!(flags & 0xf, 1 | 3); // MAP_SHARED, MAP_SHARED_VALIDATE
        if flags & MAP_ANONYMOUS != 0 && shared {
            // Shared with children forked later.
            self.m.mem.map_shared(at, len, prot, crate::memory::Shm::new(len as usize, ""), 0);
            return Ok(at as i64);
        }
        self.m.mem.map_anon(at, len, prot);
        if flags & MAP_ANONYMOUS == 0 && self.vfs.is_shm(fd) {
            let obj = self.vfs.shm(fd)?;
            let ashmem = self.vfs.fd(fd)?.path == "/dev/ashmem";
            {
                let o = obj.borrow();
                if ashmem && (o.is_empty() || off + len > page_up(o.len() as u64)) {
                    return Err(EINVAL);
                }
                const PROT_WRITE: u64 = 2;
                if shared && a[2] & PROT_WRITE != 0 && o.seals & (crate::vfs::F_SEAL_WRITE | crate::vfs::F_SEAL_FUTURE_WRITE) != 0 {
                    return Err(EPERM);
                }
            }
            if shared {
                self.m.mem.map_shared(at, len, prot, obj, off);
            } else {
                // Private: a snapshot.
                let mut buf = vec![0; len as usize];
                let k = obj.borrow().read_at(off as usize, &mut buf);
                self.poke_bytes(at, &buf[..k]).map_err(|_| ENOMEM)?;
            }
            return Ok(at as i64);
        }
        if flags & MAP_ANONYMOUS == 0 && shared {
            // Shared file mapping: the file's page-cache pages, shared by
            // every process that maps the file (init's property areas).
            let obj = self.vfs.file_pages(fd)?;
            self.m.mem.map_shared(at, len, prot, obj, off);
            let path = self.vfs.fd(fd)?.path.clone();
            self.m.mem.name(at, len, &path, off);
            return Ok(at as i64);
        }
        if flags & MAP_ANONYMOUS == 0 {
            // Private file mapping: a copy of the contents.
            // Private file mapping: the file's cached pages, copy-on-write,
            // so every process mapping a library shares one copy (and its
            // decoded and translated code).
            let f = self.vfs.fd(fd)?;
            if !matches!(f.node, crate::vfs::Node::File(_)) {
                return Err(ENODEV);
            }
            let obj = self.vfs.file_pages(fd)?;
            self.m.mem.map_file(at, len, prot, obj, off);
            let path = self.vfs.fd(fd)?.path.clone();
            self.m.mem.name(at, len, &path, off);
        }
        Ok(at as i64)
    }

    // ---------------------------------------------------------- bpf

    /// `bpf(cmd, attr, size)`: maps, programs and pins (see [`crate::bpf`]).
    fn bpf(&mut self, cmd: u64, attr: u64, size: u64) -> Result<i64, i64> {
        use crate::bpf::{Map, Obj, Prog};
        const MAP_CREATE: u64 = 0;
        const MAP_LOOKUP_ELEM: u64 = 1;
        const MAP_UPDATE_ELEM: u64 = 2;
        const MAP_DELETE_ELEM: u64 = 3;
        const MAP_GET_NEXT_KEY: u64 = 4;
        const PROG_LOAD: u64 = 5;
        const OBJ_PIN: u64 = 6;
        const OBJ_GET: u64 = 7;
        const PROG_ATTACH: u64 = 8;
        const PROG_DETACH: u64 = 9;
        const OBJ_GET_INFO_BY_FD: u64 = 15;
        const PROG_QUERY: u64 = 16;
        const RAW_TRACEPOINT_OPEN: u64 = 17;
        const MAP_FREEZE: u64 = 22;
        const LINK_CREATE: u64 = 28;
        const BPF_F_CLOEXEC_ALWAYS: bool = true; // (new BPF fds are close-on-exec)
        let size = size.min(256);
        let mut at = self.read_bytes(attr, size)?;
        at.resize(256, 0);
        let u32_at = |o: usize| u32::from_le_bytes(at[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(at[o..o + 8].try_into().unwrap());
        let name_at = |o: usize| {
            let mut n = [0u8; 16];
            n.copy_from_slice(&at[o..o + 16]);
            n
        };
        let map = |s: &Self, fd: u32| match s.vfs.bpf_obj(fd as i32 as i64)? {
            Obj::Map(m) => Ok(m),
            _ => Err(EINVAL),
        };
        match cmd {
            MAP_CREATE => {
                let m = Map::new(u32_at(0), u32_at(4), u32_at(8), u32_at(12), u32_at(16), name_at(28))?;
                self.vfs.bpf_fd(Obj::Map(std::rc::Rc::new(std::cell::RefCell::new(m))), BPF_F_CLOEXEC_ALWAYS)
            }
            MAP_LOOKUP_ELEM | MAP_UPDATE_ELEM | MAP_DELETE_ELEM | MAP_GET_NEXT_KEY => {
                let m = map(self, u32_at(0))?;
                let (ks, vs) = {
                    let m = m.borrow();
                    (m.key_size as u64, m.user_value_size() as u64)
                };
                let key = |s: &Self| s.read_bytes(u64_at(8), ks);
                match cmd {
                    MAP_LOOKUP_ELEM => {
                        let v = m.borrow().lookup(&key(self)?)?;
                        self.write_bytes(u64_at(16), &v)?;
                    }
                    MAP_UPDATE_ELEM => {
                        let (k, v) = (key(self)?, self.read_bytes(u64_at(16), vs)?);
                        m.borrow_mut().update(&k, &v, u64_at(24))?;
                    }
                    MAP_DELETE_ELEM => m.borrow_mut().delete(&key(self)?)?,
                    _ => {
                        let k = if u64_at(8) == 0 { None } else { Some(key(self)?) };
                        let next = m.borrow().next_key(k.as_deref())?;
                        self.write_bytes(u64_at(16), &next)?;
                    }
                }
                Ok(0)
            }
            PROG_LOAD => {
                let n = u32_at(4) as u64;
                if n == 0 || n > 1_000_000 {
                    return Err(EINVAL);
                }
                let insns = self.read_bytes(u64_at(8), n * 8)?;
                let p = Prog::new(u32_at(0), &insns, name_at(48));
                self.vfs.bpf_fd(Obj::Prog(std::rc::Rc::new(p)), BPF_F_CLOEXEC_ALWAYS)
            }
            OBJ_PIN => {
                let path = self.read_cstr(u64_at(0))?;
                self.vfs.bpf_pin(u32_at(8) as i32 as i64, &path).map(|_| 0)
            }
            OBJ_GET => {
                let path = self.read_cstr(u64_at(0))?;
                self.vfs.bpf_get(&path, BPF_F_CLOEXEC_ALWAYS)
            }
            OBJ_GET_INFO_BY_FD => {
                let info = match self.vfs.bpf_obj(u32_at(0) as i32 as i64)? {
                    Obj::Map(m) => m.borrow().info(),
                    Obj::Prog(p) | Obj::Link(p) => p.info(),
                };
                let n = (u32_at(4) as usize).min(info.len());
                self.write_bytes(u64_at(8), &info[..n])?;
                self.write_bytes(attr + 4, &(n as u32).to_le_bytes())?;
                Ok(0)
            }
            PROG_ATTACH | PROG_DETACH => {
                // attach_bpf_fd must be a program; the target isn't checked.
                if cmd == PROG_ATTACH && !matches!(self.vfs.bpf_obj(u32_at(4) as i32 as i64)?, Obj::Prog(_)) {
                    return Err(EINVAL);
                }
                Ok(0)
            }
            PROG_QUERY => {
                // Nothing attached anywhere: prog_cnt 0.
                self.write_bytes(attr + 32, &0u32.to_le_bytes())?;
                Ok(0)
            }
            RAW_TRACEPOINT_OPEN | LINK_CREATE => {
                let fd = if cmd == LINK_CREATE { u32_at(0) } else { u32_at(8) };
                match self.vfs.bpf_obj(fd as i32 as i64)? {
                    Obj::Prog(p) => self.vfs.bpf_fd(Obj::Link(p), BPF_F_CLOEXEC_ALWAYS),
                    _ => Err(EINVAL),
                }
            }
            MAP_FREEZE => {
                map(self, u32_at(0))?.borrow_mut().freeze();
                Ok(0)
            }
            _ => Err(EINVAL),
        }
    }

    // ---------------------------------------------------------- binder

    fn binder_ioctl(&mut self, fd: i64, cmd: u64, arg: u64) -> Flow {
        use crate::binder::*;
        let b = match self.vfs.binder(fd) {
            Ok(b) => b,
            Err(e) => return Flow::Ret(-e),
        };
        let (ctx, me, tid) = (b.ctx.clone(), b.proc, self.tid());
        ctx.set_pid(me, self.pid);
        let r = |res: Result<(), i64>| Flow::Ret(res.map_or_else(|e| -e, |_| 0));
        match cmd {
            BINDER_WRITE_READ => self.binder_write_read(&ctx, me, tid, fd, arg),
            BINDER_VERSION => r(self.write_bytes(arg, &PROTOCOL_VERSION.to_le_bytes())),
            BINDER_SET_MAX_THREADS | BINDER_ENABLE_ONEWAY_SPAM_DETECTION => Flow::Ret(0),
            BINDER_SET_CONTEXT_MGR => r(ctx.set_context_mgr(me, 0, 0, 0)),
            BINDER_SET_CONTEXT_MGR_EXT => r((|| {
                // struct flat_binder_object: type, flags, binder, cookie
                let o = self.read_bytes(arg, 24)?;
                let w = |i: usize| u64::from_le_bytes(o[i..i + 8].try_into().unwrap());
                ctx.set_context_mgr(me, w(8), w(16), u32::from_le_bytes(o[4..8].try_into().unwrap()))
            })()),
            BINDER_THREAD_EXIT => {
                ctx.thread_exit(me, tid);
                Flow::Ret(0)
            }
            _ => Flow::Ret(-EINVAL),
        }
    }

    /// `BINDER_WRITE_READ`: run the commands in the write buffer, then fill
    /// the read buffer, blocking while there is nothing to read. The
    /// consumed counts go back to the guest as they advance, so a call that
    /// blocks (and is rerun) never repeats a command.
    fn binder_write_read(&mut self, ctx: &std::rc::Rc<crate::binder::Ctx>, me: u64, tid: u64, fd: i64, arg: u64) -> Flow {
        let res = (|| -> Result<Option<Flow>, i64> {
            let b = self.read_bytes(arg, 48)?;
            let w = |i: usize| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap());
            let (w_size, mut w_done, w_buf, r_size, r_done, r_buf) = (w(0), w(1), w(2), w(3), w(4), w(5));
            while w_done < w_size {
                let cmd = self.read_u32(w_buf + w_done)?;
                let len = ((cmd >> 16) & 0x3fff) as u64;
                if w_done + 4 + len > w_size {
                    return Err(EINVAL);
                }
                let payload = self.read_bytes(w_buf + w_done + 4, len)?;
                w_done += 4 + len;
                let r = ctx.write(me, tid, cmd, &payload, self);
                self.write_bytes(arg + 8, &w_done.to_le_bytes())?;
                r?;
            }
            if r_size == 0 {
                return Ok(None);
            }
            let mut out = Vec::new();
            if r_done == 0 {
                out.extend(crate::binder::br::NOOP.to_le_bytes());
            }
            let empty = out.len();
            while let Some(item) = ctx.read(me, tid, (r_size - r_done) as usize - out.len()) {
                if let Some((addr, mut bytes, fds)) = item.mem {
                    for (pos, f) in fds {
                        let n = self.vfs.adopt(f, true)? as u32; // received descriptors are close-on-exec
                        bytes[pos..pos + 4].copy_from_slice(&n.to_le_bytes());
                    }
                    self.poke_bytes(addr, &bytes)?; // the receive area is read-only to the guest
                }
                out.extend(&item.head);
                if item.txn {
                    break;
                }
            }
            if out.len() == empty {
                if self.vfs.fd(fd)?.flags & crate::vfs::O_NONBLOCK != 0 {
                    return Err(EAGAIN);
                }
                let wait = Wait { ready: crate::ipc::Ready::Binder(ctx.clone(), me, Some(tid)), events: crate::vfs::POLLIN };
                return Ok(Some(self.block(Block::Io(wait))));
            }
            self.write_bytes(r_buf + r_done, &out)?;
            self.write_bytes(arg + 32, &(r_done + out.len() as u64).to_le_bytes())?;
            Ok(None)
        })();
        match res {
            Ok(Some(flow)) => flow,
            Ok(None) => Flow::Ret(0),
            Err(e) => Flow::Ret(-e),
        }
    }

    /// Generated files: `/proc` of this process (`maps`, `cmdline`, the
    /// SELinux context) and a permissive selinuxfs with no policy loaded.
    /// Generated /proc directories of this process: `task` (its threads)
    /// and `fd` (its open files), as (name, d_type).
    fn proc_dir(&self, g: &str) -> Option<Vec<(String, u8)>> {
        let (who, what) = g.strip_prefix("/proc/")?.split_once('/')?;
        let me = who == "self" || who.parse::<u64>().ok() == Some(self.pid);
        if !me {
            return None;
        }
        match what {
            "task" => Some(self.threads.iter().filter(|t| !matches!(t.state, TState::Dead)).map(|t| (t.tid.to_string(), 4)).collect()),
            "fd" => Some(self.vfs.open_fds().into_iter().map(|k| (k.to_string(), 10)).collect()),
            _ => None,
        }
    }

    fn proc_file(&self, g: &str) -> Option<Vec<u8>> {
        if g == ODM_BUILD_PROP && self.vfs.root.is_some() {
            // The image's own ODM properties (if any), then HyperFluid's.
            let mut b = self.vfs.read_file(g).unwrap_or_default();
            if !b.is_empty() && !b.ends_with(b"\n") {
                b.push(b'\n');
            }
            b.extend_from_slice(ODM_PROPS.as_bytes());
            return Some(b);
        }
        if let Some(f) = g.strip_prefix(SELINUXFS).and_then(|f| f.strip_prefix('/')) {
            return match f {
                // struct selinux_status_t: version 1, sequence, enforcing
                // 0, policyload, deny_unknown 0; one page, mapped by libselinux.
                "status" => {
                    let mut b = vec![0u8; 4096];
                    b[0] = 1;
                    Some(b)
                }
                "enforce" | "deny_unknown" | "reject_unknown" | "checkreqprot" => Some(b"0".to_vec()),
                "mls" => Some(b"1".to_vec()),
                "policyvers" => Some(b"33".to_vec()),
                _ => None,
            };
        }
        if g == "/proc/cgroups" {
            return Some(crate::cgroup::PROC_CGROUPS.as_bytes().to_vec());
        }
        if g == "/proc/mounts" {
            return Some(MOUNTS.iter().map(|(dev, at, fs, opt)| format!("{dev} {at} {fs} {opt} 0 0\n")).collect::<String>().into_bytes());
        }
        let rest = g.strip_prefix("/proc/")?;
        let (who, what) = rest.split_once('/')?;
        let me = who == "self" || who == "thread-self" || who.parse::<u64>().ok() == Some(self.pid) || self.threads.iter().any(|t| t.tid.to_string() == who);
        if what == "cgroup" {
            let pid = if me { self.pid } else { who.parse::<u64>().ok().filter(|p| self.procs.iter().any(|q| q.ended.is_none() && q.pid == *p))? };
            return Some(self.vfs.cgroups.borrow().proc_cgroup(pid).into_bytes());
        }
        if what == "attr/current" && (me || self.procs.iter().any(|p| p.ended.is_none() && who.parse::<u64>().ok() == Some(p.pid))) {
            return Some(b"u:r:su:s0\0".to_vec());
        }
        if !me {
            return None;
        }
        match what {
            "maps" => {
                let mut s = String::new();
                for m in self.m.mem.maps() {
                    let p = |bit: u8, c: char| if m.prot & bit != 0 { c } else { '-' };
                    let (name, off) = m.file.map_or((String::new(), 0), |(n, o)| (n.to_string(), o));
                    s += &format!(
                        "{:08x}-{:08x} {}{}{}{} {:08x} 00:00 0 {}\n",
                        m.start,
                        m.end,
                        p(1, 'r'),
                        p(2, 'w'),
                        p(4, 'x'),
                        if m.shared { 's' } else { 'p' },
                        off,
                        if name.is_empty() { String::new() } else { format!("         {name}") }
                    );
                }
                Some(s.into_bytes())
            }
            "cmdline" => Some(format!("{}\0", self.exe).into_bytes()),
            "stat" => {
                // pid (comm) state ppid ... with startstack (field 28) in the
                // main thread's stack, where bionic looks for it.
                let comm: String = self.exe.rsplit('/').next().unwrap_or("").chars().take(15).collect();
                let ticks = self.m.retired * NS_PER_INSN / 10_000_000;
                let mut f = vec!["0".to_string(); 52];
                f[0] = self.pid.to_string();
                f[1] = format!("({comm})");
                f[2] = "R".into();
                f[3] = self.ppid.to_string();
                f[4] = self.pid.to_string();
                f[5] = self.pid.to_string();
                f[13] = ticks.to_string();
                f[17] = "20".into();
                f[19] = self.live_threads().to_string();
                f[27] = (ADDR_TOP - PAGE).to_string();
                Some((f.join(" ") + "\n").into_bytes())
            }
            "mounts" => self.proc_file("/proc/mounts"),
            w if w.starts_with("ns/") => Some(Vec::new()),
            "mountinfo" => Some(
                MOUNTS
                    .iter()
                    .enumerate()
                    .map(|(i, (dev, at, fs, opt))| format!("{} {} 0:{} / {at} {opt} - {fs} {dev} {opt}\n", 20 + i, if i == 0 { 1 } else { 20 }, i + 1))
                    .collect::<String>()
                    .into_bytes(),
            ),
            // The SELinux context (there is no policy: everything is allowed).
            "attr/current" => Some(b"u:r:su:s0\0".to_vec()),
            _ => None,
        }
    }

    /// Print the current thread's call stack (frame-pointer walk) as
    /// `file+offset` lines: `--strace` diagnostics for aborts and faults.
    fn backtrace(&self, why: &str) {
        let c = &self.m.cpu;
        eprintln!("[strace {}] {why} backtrace:", self.tid());
        eprintln!("    #00 pc {}", self.m.mem.symbolize(c.pc));
        eprintln!("    #01 lr {}", self.m.mem.symbolize(c.x[30]));
        let mut fp = c.x[29];
        for i in 2..32 {
            let (Ok(next), Ok(ret)) = (self.m.mem.read(fp, 3), self.m.mem.read(fp + 8, 3)) else { break };
            if ret == 0 {
                break;
            }
            eprintln!("    #{i:02} {}", self.m.mem.symbolize(ret));
            if next <= fp {
                break;
            }
            fp = next;
        }
    }

    /// `/proc/self/exe` (and by pid) stands for the running program: the
    /// program's own path, for stat, access and open. Other paths unchanged.
    fn exe_path(&self, g: String) -> String {
        match self.proc_link(&g) {
            Some(Ok(t)) if g.ends_with("/exe") => t,
            _ => g,
        }
    }

    /// `readlink` of `/proc/self/exe`, `/proc/self/fd/N` (or by pid, or
    /// `/proc/thread-self`): None when `path` is not one of these.
    fn proc_link(&self, path: &str) -> Option<Result<String, i64>> {
        let rest = path.strip_prefix("/proc/")?;
        let (who, what) = rest.split_once('/')?;
        let me = who == "self" || who == "thread-self" || who.parse::<u64>().ok() == Some(self.pid) || self.threads.iter().any(|t| t.tid.to_string() == who);
        if !me {
            return None;
        }
        if let Some(ns) = what.strip_prefix("ns/") {
            // One namespace of each kind, shared by every process.
            return Some(Ok(format!("{ns}:[4026531840]")));
        }
        if what == "exe" {
            return Some(Ok(self.exe.clone()));
        }
        let n: i64 = what.strip_prefix("fd/")?.parse().ok()?;
        Some(self.vfs.fd(n).map_err(|_| ENOENT).map(|f| match f.node {
            crate::vfs::Node::Pipe(_) => format!("pipe:[{}]", 4000 + n),
            crate::vfs::Node::Sock(_) => format!("socket:[{}]", 5000 + n),
            crate::vfs::Node::Stdin | crate::vfs::Node::Stdout | crate::vfs::Node::Stderr => "/dev/pts/0".into(),
            crate::vfs::Node::Event(_) => "anon_inode:[eventfd]".into(),
            crate::vfs::Node::Timer(_) => "anon_inode:[timerfd]".into(),
            crate::vfs::Node::Signal(_) => "anon_inode:[signalfd]".into(),
            crate::vfs::Node::Epoll(_) => "anon_inode:[eventpoll]".into(),
            _ => f.path.clone(),
        }))
    }

    /// Android's `/dev/ashmem` ioctls (`ASHMEM_*`).
    /// Fences: `/dev/goldfish_sync` ('@') and sync files ('>'). Every
    /// fence is signaled (the host's GL work is done when its call returns).
    fn sync_ioctl(&mut self, cmd: u64, arg: u64) -> Result<i64, i64> {
        match (cmd >> 8 & 0xff, cmd & 0xff) {
            // GOLDFISH_SYNC_IOC_QUEUE_WORK {glsync, syncthread, fence_fd_out}
            (0x40, 0) => {
                let f = self.vfs.fence()?;
                self.write_bytes(arg + 16, &(f as i32).to_le_bytes())?;
            }
            // SYNC_IOC_MERGE {name[32], fd2, fence_out, flags, pad}
            (0x3e, 3) => {
                let f = self.vfs.fence()?;
                self.write_bytes(arg + 36, &(f as i32).to_le_bytes())?;
            }
            // SYNC_IOC_FILE_INFO {name[32], status, flags, num_fences, pad, sync_fence_info}
            (0x3e, 4) => {
                let want = self.m.mem.read(arg + 40, 2).map_err(|_| EFAULT)?;
                let list = self.m.mem.read(arg + 48, 3).map_err(|_| EFAULT)?;
                let mut name = [0u8; 32];
                name[..10].copy_from_slice(b"hyperfluid");
                self.write_bytes(arg, &name)?;
                self.write_bytes(arg + 32, &1i32.to_le_bytes())?;
                self.write_bytes(arg + 40, &1u32.to_le_bytes())?;
                if want >= 1 && list != 0 {
                    // sync_fence_info {obj_name[32], driver_name[32], status, flags, timestamp_ns}
                    let mut info = [0u8; 80];
                    info[..8].copy_from_slice(b"timeline");
                    info[32..40].copy_from_slice(b"goldfish");
                    info[64..68].copy_from_slice(&1i32.to_le_bytes());
                    self.write_bytes(list, &info)?;
                }
            }
            _ => return Err(ENOTTY),
        }
        Ok(0)
    }

    /// The goldfish address space device's ioctls ('G').
    fn addr_space_ioctl(&mut self, fd: i64, cmd: u64, arg: u64) -> Result<i64, i64> {
        let s = self.vfs.addr_space(fd)?;
        let u64_at = |m: &Self, k: u64| m.m.mem.read(arg + 8 * k, 3).map_err(|_| EFAULT);
        match cmd & 0xff {
            10 => {
                // ALLOCATE_BLOCK {size, offset, phys_addr}
                let size = u64_at(self, 0)?;
                let off = s.borrow_mut().allocate(size);
                self.write_bytes(arg + 8, &off.to_le_bytes())?;
                self.write_bytes(arg + 16, &(off + (1 << 32)).to_le_bytes())?;
            }
            11 | 14 => {
                // DEALLOCATE_BLOCK / UNCLAIM_SHARED (offset)
                let off = u64_at(self, 0)?;
                s.borrow_mut().blocks.remove(&off);
            }
            12 => {
                // PING {offset, size, metadata, ...}: the host's answer
                // (metadata) is 0, success.
                self.write_bytes(arg + 16, &0u64.to_le_bytes())?;
            }
            13 => {
                // CLAIM_SHARED {offset, size}: a region the host shares.
                let (off, size) = (u64_at(self, 0)?, u64_at(self, 1)?);
                s.borrow_mut().blocks.entry(off).or_insert_with(|| crate::memory::Shm::new(size as usize, "goldfish_address_space"));
            }
            _ => return Err(ENOTTY),
        }
        Ok(0)
    }

    fn ashmem_ioctl(&mut self, fd: i64, cmd: u64, arg: u64) -> Result<i64, i64> {
        let obj = self.vfs.shm(fd)?;
        match cmd {
            0x4100_7701 => {
                // SET_NAME
                let name = self.read_cstr(arg)?;
                obj.borrow_mut().name = name.chars().take(255).collect();
                Ok(0)
            }
            0x8100_7702 => {
                // GET_NAME
                let mut b = obj.borrow().name.clone().into_bytes();
                b.push(0);
                self.write_bytes(arg, &b).map(|_| 0)
            }
            0x4008_7703 => {
                // SET_SIZE (the size itself, not a pointer)
                obj.borrow_mut().set_len(arg as usize);
                Ok(0)
            }
            0x7704 => Ok(obj.borrow().len() as i64), // GET_SIZE
            0x4008_7705 => Ok(0),                    // SET_PROT_MASK
            0x7706 => Ok(7),                         // GET_PROT_MASK: read, write, exec
            0x4008_7707 | 0x4008_7708 => Ok(0),      // PIN (was not purged), UNPIN
            0x7709 => Ok(1),                         // GET_PIN_STATUS: pinned
            0x770a => Ok(0),                         // PURGE_ALL_CACHES
            _ => Err(ENOTTY),
        }
    }

    /// `mremap(old, old_size, new_size, flags, new_addr)`: shrink in place,
    /// or move (`MREMAP_MAYMOVE`, `MREMAP_FIXED`) to grow or relocate.
    fn mremap(&mut self, a: [u64; 6]) -> Result<i64, i64> {
        const MAYMOVE: u64 = 1;
        const FIXED: u64 = 2;
        let (old, old_size, new_size, flags) = (a[0] & crate::memory::TAG_MASK, page_up(a[1]), page_up(a[2]), a[3]);
        if old % PAGE != 0 || new_size == 0 || (flags & FIXED != 0 && flags & MAYMOVE == 0) {
            return Err(EINVAL);
        }
        if !self.m.mem.is_mapped(old, old_size) {
            return Err(EFAULT);
        }
        if flags & FIXED == 0 && new_size <= old_size {
            if new_size < old_size {
                self.m.mem.unmap(old + new_size, old_size - new_size);
                self.free_mmap(old + new_size, old_size - new_size);
            }
            return Ok(old as i64);
        }
        if flags & MAYMOVE == 0 {
            return Err(ENOMEM); // (growing in place is not supported)
        }
        let to = if flags & FIXED != 0 {
            let to = a[4] & crate::memory::TAG_MASK;
            if !to.is_multiple_of(PAGE) {
                return Err(EINVAL);
            }
            self.m.mem.unmap(to, new_size);
            self.take_fixed(to, new_size);
            to
        } else {
            self.alloc_mmap(new_size).ok_or(ENOMEM)?
        };
        // Move the pages themselves (no copying), then trim or extend.
        let prot = self.m.mem.prot_at(old + old_size - 1).unwrap_or(0);
        let keep = old_size.min(new_size);
        self.m.mem.remap(old, keep, to);
        if old_size > keep {
            self.m.mem.unmap(old + keep, old_size - keep);
        }
        self.free_mmap(old, old_size);
        if new_size > keep {
            self.m.mem.map_anon(to + keep, new_size - keep, prot);
        }
        Ok(to as i64)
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
                // FUTEX_WAIT: relative timeout. WAIT_BITSET: absolute, on
                // CLOCK_REALTIME if FUTEX_CLOCK_REALTIME (256) is set.
                let deadline = match self.read_timespec(a[3]) {
                    Ok(None) => None,
                    Ok(Some(ns)) if op == WAIT => Some(self.clock.get().saturating_add(ns)),
                    Ok(Some(ns)) => Some(ns.saturating_sub(self.clock_ns(if a[1] & 256 != 0 { 0 } else { 1 }) - self.clock.get())),
                    Err(e) => return Flow::Ret(-e),
                };
                self.threads[self.cur].state = TState::Futex { addr, bitset, deadline };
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
    fn io_result(&mut self, fd: i64, r: i64, done: i64, write: bool) -> Flow {
        if r >= 0 {
            return Flow::Ret(r);
        }
        if done > 0 {
            return Flow::Ret(done);
        }
        if r == -EBLOCK {
            return match self.vfs.wait_on(fd, write) {
                Some(w) => self.block(Block::Io(w)),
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
        let vfs = match target {
            None => &self.vfs,
            Some(k) => &self.procs[k].vfs,
        };
        if sig != SIGKILL && vfs.signalfd_post(sig, 0, self.pid as u32, 0) {
            return Flow::Ret(0); // SI_USER, read from the signalfd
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
        self.vfs.cgroups.borrow_mut().fork(self.pid, pid);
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
            mmap_holes: self.mmap_holes.clone(),
            exe: self.exe.clone(),
            last_exit: 0,
            sigact: self.sigact,
            sigpend: 0,
            alarm: None,
            ended: None,
        });
        Flow::Ret(pid as i64)
    }

    /// A `struct timespec` in nanoseconds (None for a NULL pointer).
    fn read_timespec(&self, ptr: u64) -> Result<Option<u64>, i64> {
        if ptr == 0 {
            return Ok(None);
        }
        let b = self.read_bytes(ptr, 16)?;
        let sec = i64::from_le_bytes(b[0..8].try_into().unwrap());
        let nsec = i64::from_le_bytes(b[8..16].try_into().unwrap());
        if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
            return Err(EINVAL);
        }
        Ok(Some((sec as u64).saturating_mul(1_000_000_000).saturating_add(nsec as u64)))
    }

    fn write_timespec(&mut self, ptr: u64, ns: u64) -> Result<(), i64> {
        let mut b = (ns / 1_000_000_000).to_le_bytes().to_vec();
        b.extend((ns % 1_000_000_000).to_le_bytes());
        self.write_bytes(ptr, &b)
    }

    /// The virtual time on clock `id`, in nanoseconds.
    fn clock_ns(&self, id: u64) -> u64 {
        match id {
            0 | 8 | 11 => self.wall_base + self.clock.get(), // REALTIME (and _ALARM, TAI)
            _ => self.clock.get(), // MONOTONIC, BOOTTIME, CPUTIME and friends
        }
    }

    /// `nanosleep` / `clock_nanosleep`: wait in virtual time.
    fn sleep(&mut self, clock: u64, absolute: bool, req: u64) -> Flow {
        let ns = match self.read_timespec(req) {
            Ok(Some(ns)) => ns,
            Ok(None) => return Flow::Ret(-EFAULT),
            Err(e) => return Flow::Ret(-e),
        };
        let now = self.clock.get();
        let deadline = if absolute { ns.saturating_sub(self.clock_ns(clock) - now) } else { now.saturating_add(ns) };
        if deadline <= now {
            return Flow::Yield(0);
        }
        self.block(Block::Sleep(deadline))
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
        let timeout = match self.read_timespec(a[2]) {
            Ok(t) => t,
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
            } else if let Some(r) = self.vfs.ready_of(fd).ok().filter(|r| !matches!(r, crate::ipc::Ready::Always)) {
                waits.push(Wait { ready: r, events });
            }
        }
        if let Err(e) = self.write_bytes(ptr, &fds) {
            return Flow::Ret(-e);
        }
        if ready > 0 || timeout == Some(0) || timed_out {
            return Flow::Ret(ready);
        }
        self.block(Block::Poll { waits, deadline: timeout.map(|ns| self.clock.get().saturating_add(ns)) })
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
        let timeout = match self.read_timespec(a[4]) {
            Ok(t) => t,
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
                let events = if want_r { POLLIN } else { 0 } | if want_w { POLLOUT } else { 0 };
                if let Ok(r) = self.vfs.ready_of(fd as i64) {
                    waits.push(Wait { ready: r, events });
                }
            }
        }
        if ready > 0 || timeout == Some(0) || timed_out {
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
        self.block(Block::Poll { waits, deadline: timeout.map(|ns| self.clock.get().saturating_add(ns)) })
    }

    // ---------------------------------------------------------- epoll, timerfd, sockets

    fn epoll_ctl(&mut self, a: [u64; 6]) -> Result<i64, i64> {
        let (epfd, op, fd) = (a[0] as i64, a[1], a[2] as i64);
        let ep = self.vfs.epoll(epfd)?;
        if fd == epfd {
            return Err(EINVAL);
        }
        // Regular files and directories can't be watched (always ready);
        // /proc files can (init watches /proc/mounts for EPOLLPRI, which
        // never comes: nothing is ever mounted).
        let f = self.vfs.fd(fd)?;
        if matches!(f.node, crate::vfs::Node::File(_) | crate::vfs::Node::Shm(..) | crate::vfs::Node::Dir(..)) && !f.path.starts_with("/proc/") {
            return Err(EPERM);
        }
        let ready = self.vfs.ready_of(fd)?;
        let (events, data) = if op == 2 {
            (0, 0)
        } else {
            let b = self.read_bytes(a[3], 16)?; // struct epoll_event: u32 events, (pad), u64 data
            (u32::from_le_bytes(b[0..4].try_into().unwrap()), u64::from_le_bytes(b[8..16].try_into().unwrap()))
        };
        let r = ep.borrow_mut().ctl(op, fd, ready, events, data);
        r.map(|_| 0)
    }

    fn epoll_wait(&mut self, a: [u64; 6], timeout: Option<u64>) -> Flow {
        let (epfd, evp, max) = (a[0] as i64, a[1], a[2] as i32);
        if max <= 0 || max > 1 << 16 {
            return Flow::Ret(-EINVAL);
        }
        let ep = match self.vfs.epoll(epfd) {
            Ok(e) => e,
            Err(e) => return Flow::Ret(-e),
        };
        let vfs = &self.vfs;
        let got = ep.borrow_mut().collect(max as usize, |fd, r| vfs.ready_of(fd).is_ok_and(|x| x.same(r)));
        let timed_out = std::mem::take(&mut self.threads[self.cur].timed_out);
        if !got.is_empty() {
            let mut b = Vec::with_capacity(got.len() * 16);
            for (ev, data) in &got {
                b.extend(ev.to_le_bytes());
                b.extend([0; 4]);
                b.extend(data.to_le_bytes());
            }
            return match self.write_bytes(evp, &b) {
                Ok(()) => Flow::Ret(got.len() as i64),
                Err(e) => Flow::Ret(-e),
            };
        }
        if timed_out || timeout == Some(0) {
            return Flow::Ret(0);
        }
        let deadline = timeout.map(|ns| self.clock.get().saturating_add(ns));
        self.block(Block::Poll { waits: vec![Wait { ready: crate::ipc::Ready::Epoll(ep), events: crate::vfs::POLLIN }], deadline })
    }

    /// timerfd_settime(fd, flags, new, old) / timerfd_gettime(fd, cur).
    /// struct itimerspec = { interval, value } as timespecs.
    fn timerfd_time(&mut self, n: u64, a: [u64; 6]) -> Result<i64, i64> {
        let t = self.vfs.timer(a[0] as i64)?;
        let (old_ptr, prev) = if n == nr::TIMERFD_GETTIME {
            (a[1], t.borrow().get())
        } else {
            let interval = self.read_timespec(a[2])?.ok_or(EFAULT)?;
            let value = self.read_timespec(a[2] + 16)?.ok_or(EFAULT)?;
            (a[3], t.borrow_mut().set(a[1] & 1 != 0, interval, value)) // TFD_TIMER_ABSTIME
        };
        if old_ptr != 0 {
            self.write_timespec(old_ptr, prev.0)?;
            self.write_timespec(old_ptr + 16, prev.1)?;
        }
        Ok(0)
    }

    /// A `sockaddr_un` as a name: "/guest/path" or "@abstract".
    fn read_sockaddr(&self, addr: u64, len: u64) -> Result<String, i64> {
        if !(3..=110).contains(&len) {
            return Err(EINVAL);
        }
        let b = self.read_bytes(addr, len)?;
        if u16::from_le_bytes([b[0], b[1]]) != 1 {
            return Err(EAFNOSUPPORT);
        }
        let path = &b[2..];
        if path[0] == 0 {
            return Ok(format!("@{}", String::from_utf8_lossy(&path[1..])));
        }
        let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
        self.vfs.resolve(AT_FDCWD, &String::from_utf8_lossy(&path[..end]))
    }

    /// Store a socket name at `addr`, `*lenp` = its full length (unnamed: family only).
    fn write_sockaddr(&mut self, addr: u64, lenp: u64, name: Option<&str>) -> Result<(), i64> {
        if addr == 0 || lenp == 0 {
            return Ok(());
        }
        let mut b = 1u16.to_le_bytes().to_vec(); // AF_UNIX
        match name {
            Some(n) if n.starts_with('@') => {
                b.push(0);
                b.extend(&n.as_bytes()[1..]);
            }
            Some(n) => {
                b.extend(n.as_bytes());
                b.push(0);
            }
            None => {}
        }
        let cap = self.read_u32(lenp)? as usize;
        self.write_bytes(addr, &b[..b.len().min(cap)])?;
        self.write_bytes(lenp, &(b.len() as u32).to_le_bytes())
    }

    fn peer_name(&mut self, fd: i64) -> Option<String> {
        match self.vfs.sock(fd).ok()? {
            crate::ipc::Sock::Connected { peer, .. } => peer.clone(),
            _ => None,
        }
    }

    /// struct msghdr: (iovecs, control bytes).
    fn read_msghdr(&self, p: u64) -> Result<Msg, i64> {
        let b = self.read_bytes(p, 56)?;
        let w = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        let iov = self.iovecs(w(16), w(24))?;
        let ctl = self.read_bytes(w(32), w(40).min(4096))?;
        Ok((iov, ctl))
    }

    fn gather(&self, iov: &[(u64, u64)]) -> Result<Vec<u8>, i64> {
        let mut v = Vec::new();
        for &(base, len) in iov {
            v.extend(self.read_bytes(base, len)?);
        }
        Ok(v)
    }

    fn scatter(&mut self, iov: &[(u64, u64)], data: &[u8]) -> Result<(), i64> {
        let mut off = 0;
        for &(base, len) in iov {
            let k = (len as usize).min(data.len() - off);
            self.write_bytes(base, &data[off..off + k])?;
            off += k;
        }
        Ok(())
    }

    const MSG_DONTWAIT: u64 = 0x40;
    const MSG_NOSIGNAL: u64 = 0x4000;

    /// The descriptors in a `sendmsg` control buffer (`SCM_RIGHTS`),
    /// copied so they stay open in flight. Other messages are ignored.
    fn rights(&self, ctl: &[u8]) -> Result<Vec<crate::vfs::Fd>, i64> {
        let mut fds = Vec::new();
        let mut off = 0;
        // struct cmsghdr: u64 len, i32 level, i32 type, data (8-aligned).
        while off + 16 <= ctl.len() {
            let len = u64::from_le_bytes(ctl[off..off + 8].try_into().unwrap()) as usize;
            if len < 16 || len > ctl.len() - off {
                return Err(EINVAL);
            }
            if ctl[off + 8..off + 16] == [1, 0, 0, 0, 1, 0, 0, 0] {
                // SOL_SOCKET, SCM_RIGHTS
                for c in ctl[off + 16..off + len].as_chunks::<4>().0 {
                    fds.push(self.vfs.share(i32::from_le_bytes(*c) as i64)?);
                }
            }
            off += (len + 7) & !7;
        }
        if fds.len() > 253 {
            return Err(EINVAL); // SCM_MAX_FD
        }
        Ok(fds)
    }

    /// Install received descriptors and describe them in the `recvmsg`
    /// control buffer (room for `cap` bytes). Those that don't fit are
    /// closed. Returns (control length, truncated).
    fn put_rights(&mut self, msg: u64, cap: usize, fds: Vec<crate::vfs::Fd>, cloexec: bool) -> Result<(usize, bool), i64> {
        if fds.is_empty() {
            return Ok((0, false));
        }
        let fit = if cap >= 20 { ((cap - 16) / 4).min(fds.len()) } else { 0 };
        let truncated = fit < fds.len();
        let mut b = Vec::new();
        for f in fds.into_iter().take(fit) {
            b.extend((self.vfs.adopt(f, cloexec)? as i32).to_le_bytes());
        }
        if fit == 0 {
            return Ok((0, truncated));
        }
        let len = 16 + b.len();
        let mut c = (len as u64).to_le_bytes().to_vec();
        c.extend([1, 0, 0, 0, 1, 0, 0, 0]);
        c.extend(b);
        let ctl = u64::from_le_bytes(self.read_bytes(msg + 32, 8)?.try_into().unwrap());
        self.write_bytes(ctl, &c)?;
        Ok((((len + 7) & !7).min(cap), truncated))
    }

    /// send/sendto/sendmsg on a connected socket (or any writable fd).
    fn send(&mut self, fd: i64, data: &[u8], fds: Vec<crate::vfs::Fd>, flags: u64, out: &mut dyn Write) -> Flow {
        let dontwait = flags & Self::MSG_DONTWAIT != 0;
        let sent = if fds.is_empty() { self.vfs.write_ext(fd, data, dontwait) } else { self.vfs.send_fds(fd, data, fds, dontwait).map(|n| WriteTo::Done(n as i64)) };
        let r = match sent {
            Ok(WriteTo::Out(d)) => {
                let _ = out.write_all(d);
                d.len() as i64
            }
            Ok(WriteTo::Done(n)) => n,
            Err(e) => -e,
        };
        if r == -EPIPE && flags & Self::MSG_NOSIGNAL != 0 {
            return Flow::Ret(r);
        }
        self.io_result(fd, r, 0, true)
    }

    /// recv/recvfrom/recvmsg: up to `len` bytes, and any descriptors sent with them.
    fn recv(&mut self, fd: i64, len: u64, flags: u64) -> Result<(Vec<u8>, Vec<crate::vfs::Fd>), i64> {
        const MSG_PEEK: u64 = 2;
        let mut buf = vec![0; len.min(1 << 24) as usize];
        let (n, fds) = self.vfs.recv(fd, &mut buf, flags & Self::MSG_DONTWAIT != 0, flags & MSG_PEEK != 0)?;
        buf.truncate(n);
        Ok((buf, fds))
    }

    fn getsockopt(&mut self, fd: i64, a: [u64; 6]) -> Result<i64, i64> {
        let s = self.vfs.sock(fd)?;
        let (stype, listening) = (s.stype(), matches!(s, crate::ipc::Sock::Listening(_)));
        let val: Vec<u8> = match (a[1], a[2]) {
            (1, 3) => (stype as i32).to_le_bytes().to_vec(),                        // SO_TYPE
            (1, 7) | (1, 8) => (crate::ipc::PIPE_CAP as i32).to_le_bytes().to_vec(), // SO_SNDBUF, SO_RCVBUF
            (1, 30) => (listening as i32).to_le_bytes().to_vec(),                   // SO_ACCEPTCONN
            (1, 17) => {
                // SO_PEERCRED: { pid, uid, gid } (the peer is in this guest: uid 0)
                let mut v = (self.pid as i32).to_le_bytes().to_vec();
                v.extend([0; 8]);
                v
            }
            _ => 0i32.to_le_bytes().to_vec(), // SO_ERROR and others: 0
        };
        let cap = self.read_u32(a[4])? as usize;
        self.write_bytes(a[3], &val[..val.len().min(cap)])?;
        self.write_bytes(a[4], &(val.len().min(cap) as u32).to_le_bytes())?;
        Ok(0)
    }

    /// A socket call on an internet socket. With no network, sockets can
    /// be bound and configured but reach nothing; raw sockets carry
    /// netfilter's table interface (`iptables`).
    fn inet_call(&mut self, n: u64, fd: i64, a: [u64; 6]) -> Result<i64, i64> {
        const ENETUNREACH: i64 = 101;
        const SOL_IP: u64 = 0;
        const SOL_IPV6: u64 = 41;
        let (family, stype) = self.vfs.inet_of(fd).ok_or(EBADF)?;
        let v6 = family == 10;
        let nf_level = if v6 { SOL_IPV6 } else { SOL_IP };
        match n {
            nr::BIND | nr::LISTEN | nr::SHUTDOWN => Ok(0),
            nr::CONNECT | nr::SENDTO | nr::SENDMSG => Err(ENETUNREACH),
            nr::ACCEPT | nr::ACCEPT4 | nr::RECVFROM | nr::RECVMSG => Err(EAGAIN),
            nr::GETSOCKNAME | nr::GETPEERNAME => {
                if n == nr::GETPEERNAME {
                    return Err(ENOTCONN);
                }
                // The unspecified address, port 0.
                let mut sa = vec![0u8; if v6 { 28 } else { 16 }];
                sa[0..2].copy_from_slice(&(family as u16).to_le_bytes());
                let cap = self.read_u32(a[2])? as usize;
                self.write_bytes(a[1], &sa[..sa.len().min(cap)])?;
                self.write_bytes(a[2], &(sa.len() as u32).to_le_bytes())?;
                Ok(0)
            }
            nr::SETSOCKOPT if a[1] == nf_level && stype == 3 && a[2] == crate::netfilter::SO_SET_REPLACE => {
                let req = self.read_bytes(a[3], a[4].min(64 << 20))?;
                let (counters, num) = self.vfs.netfilter.borrow_mut().replace(v6, &req)?;
                // The old table's counters go back to userspace (all zero).
                if counters != 0 {
                    self.write_bytes(counters, &vec![0u8; num as usize * 16])?;
                }
                Ok(0)
            }
            nr::SETSOCKOPT => Ok(0),
            nr::GETSOCKOPT if a[1] == nf_level && stype == 3 && (64..=67).contains(&a[2]) => {
                let len = self.read_u32(a[4])? as u64;
                let req = self.read_bytes(a[3], len.min(64 << 20))?;
                let ans = self.vfs.netfilter.borrow().get(v6, a[2], &req)?;
                if ans.len() as u64 > len {
                    return Err(EINVAL);
                }
                self.write_bytes(a[3], &ans)?;
                self.write_bytes(a[4], &(ans.len() as u32).to_le_bytes())?;
                Ok(0)
            }
            _ => {
                // SO_TYPE, and 0 for the rest (SO_ERROR included).
                let val = if (a[1], a[2]) == (1, 3) { stype as i32 } else { 0 };
                let cap = self.read_u32(a[4])? as usize;
                self.write_bytes(a[3], &val.to_le_bytes()[..4.min(cap)])?;
                self.write_bytes(a[4], &(4.min(cap) as u32).to_le_bytes())?;
                Ok(0)
            }
        }
    }

    /// `waitid(idtype, id, infop, options)`: like wait4, with a siginfo
    /// result and `WNOWAIT` (leave the child to be reaped later).
    fn waitid(&mut self, a: [u64; 6]) -> Flow {
        const WNOHANG: u64 = 1;
        const WNOWAIT: u64 = 0x0100_0000;
        let want: i64 = match a[0] {
            0 | 2 => -1, // P_ALL, P_PGID (groups are not modeled)
            1 => a[1] as i32 as i64,
            _ => return Flow::Ret(-EINVAL),
        };
        let me = self.pid;
        let mine = |p: &Parked| p.ppid == me && (want < 0 || p.pid == want as u64);
        if !self.procs.iter().any(mine) {
            return Flow::Ret(-ECHILD);
        }
        let Some(k) = self.procs.iter().position(|p| mine(p) && p.ended.is_some()) else {
            if a[3] & WNOHANG != 0 {
                let _ = self.write_bytes(a[2], &[0; 128]); // si_pid 0: nothing yet
                return Flow::Ret(0);
            }
            return self.block(Block::Child(want));
        };
        let (pid, how) = (self.procs[k].pid, self.procs[k].ended.unwrap());
        let (code, status) = match how {
            Term::Code(c) => (1i32, c), // CLD_EXITED
            Term::Sig(s) => (2, s),     // CLD_KILLED
        };
        let mut info = [0u8; 128];
        info[0..4].copy_from_slice(&(SIGCHLD as u32).to_le_bytes());
        info[8..12].copy_from_slice(&code.to_le_bytes());
        info[16..20].copy_from_slice(&(pid as u32).to_le_bytes());
        info[24..28].copy_from_slice(&status.to_le_bytes());
        if let Err(e) = self.write_bytes(a[2], &info) {
            return Flow::Ret(-e);
        }
        if a[3] & WNOWAIT == 0 {
            let p = self.procs.remove(k);
            self.retired_other += p.m.retired;
        }
        Flow::Ret(0)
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
        let new = Process::from_elf_in(&data, &args, &env, self.ram as usize, self.vfs.view()).map_err(|msg| {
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
        self.mmap_holes = new.mmap_holes;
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
        GETITIMER => "getitimer",
        SETITIMER => "setitimer",
        CLOCK_GETRES => "clock_getres",
        GETTIMEOFDAY => "gettimeofday",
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
        EVENTFD2 => "eventfd2",
        MREMAP => "mremap",
        RT_TGSIGQUEUEINFO => "rt_tgsigqueueinfo",
        STATFS => "statfs",
        FCHMOD => "fchmod",
        FCHMODAT => "fchmodat",
        FCHMODAT2 => "fchmodat2",
        FCHOWNAT => "fchownat",
        FCHOWN => "fchown",
        CAPGET => "capget",
        CAPSET => "capset",
        FSTATFS => "fstatfs",
        SCHED_SETPARAM => "sched_setparam",
        SCHED_SETSCHEDULER => "sched_setscheduler",
        SCHED_GETSCHEDULER => "sched_getscheduler",
        SCHED_GETPARAM => "sched_getparam",
        SCHED_GET_PRIORITY_MAX => "sched_get_priority_max",
        SCHED_GET_PRIORITY_MIN => "sched_get_priority_min",
        MEMFD_CREATE => "memfd_create",
        EPOLL_CREATE1 => "epoll_create1",
        EPOLL_CTL => "epoll_ctl",
        EPOLL_PWAIT => "epoll_pwait",
        EPOLL_PWAIT2 => "epoll_pwait2",
        TIMERFD_CREATE => "timerfd_create",
        TIMERFD_SETTIME => "timerfd_settime",
        TIMERFD_GETTIME => "timerfd_gettime",
        SOCKET => "socket",
        SOCKETPAIR => "socketpair",
        BIND => "bind",
        LISTEN => "listen",
        ACCEPT => "accept",
        ACCEPT4 => "accept4",
        CONNECT => "connect",
        GETSOCKNAME => "getsockname",
        GETPEERNAME => "getpeername",
        SENDTO => "sendto",
        RECVFROM => "recvfrom",
        SETSOCKOPT => "setsockopt",
        GETSOCKOPT => "getsockopt",
        SHUTDOWN => "shutdown",
        SENDMSG => "sendmsg",
        RECVMSG => "recvmsg",
        _ => return format!("syscall_{n}"),
    };
    s.to_string()
}

impl crate::binder::Mem for Process {
    fn read(&self, addr: u64, len: u64) -> Result<Vec<u8>, i64> {
        self.read_bytes(addr, len)
    }
    fn share(&self, fd: i64) -> Result<crate::vfs::Fd, i64> {
        self.vfs.share(fd)
    }
}
