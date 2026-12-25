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

mod smp;
mod more;
mod trace;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::elf::{self, LoadedElf};
use crate::machine::{Arch, Cpu, Exit, Fault, Machine};
use crate::memory::{Memory, PROT_R, PROT_W};
use crate::signal::*;
use crate::ipc::{Clock, Wait};
use crate::waits::{Entry, Needs, Waits};
use crate::vfs::{errno::*, Vfs, WriteTo, AT_FDCWD, O_CLOEXEC};

/// First guest address; everything below faults (catches NULL dereferences).
pub const RAM_BASE: u64 = 0x1_0000;
/// End of the user address space (47 bits: x86-64 user space, and valid on arm64).
pub const ADDR_TOP: u64 = 1 << 47;
/// The RAM size the guest is told about (`sysinfo`). Memory itself is only
/// limited by the host: pages exist once they are written.
pub const DEFAULT_RAM: usize = 4 << 30;
pub const STACK_SIZE: u64 = 8 << 20;
/// Space reserved for `brk` growth.
pub const BRK_MAX: u64 = 64 << 20;
const PAGE: u64 = 4096;
/// Instructions a thread runs before the scheduler switches to the next one.
pub const SLICE: u64 = 20_000;
/// So many urgent threads may run before one of the others gets a turn.
const URGENT_RUN: u32 = 8;
/// Background threads get one turn after so many of the others (about what
/// Linux gives nice 10 next to nice 0).
const LOW_WAIT: u32 = 8;
/// Android gives each process an `oom_score_adj`. Above this one it is
/// neither on the screen, nor playing, nor used by one that is.
const PERCEPTIBLE: u32 = 200;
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
    pub const SPLICE: u64 = 76;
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
    pub const INOTIFY_INIT1: u64 = 26;
    pub const INOTIFY_ADD_WATCH: u64 = 27;
    pub const INOTIFY_RM_WATCH: u64 = 28;
    pub const FDATASYNC: u64 = 83;
    pub const SYNC_FILE_RANGE: u64 = 84;
    pub const SYNCFS: u64 = 267;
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
    pub const TIMER_CREATE: u64 = 107;
    pub const TIMER_GETTIME: u64 = 108;
    pub const TIMER_GETOVERRUN: u64 = 109;
    pub const TIMER_SETTIME: u64 = 110;
    pub const TIMER_DELETE: u64 = 111;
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
    pub const RT_SIGQUEUEINFO: u64 = 138;
    pub const CLONE: u64 = 220;
    pub const EXECVE: u64 = 221;
    pub const EXECVEAT: u64 = 281;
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
    pub const PTRACE: u64 = 117;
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
    pub const AT_SYSINFO_EHDR: u64 = 33;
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
    /// By its tracer. `rerun`: in the middle of a system call that waits,
    /// which starts over.
    Stopped { rerun: bool },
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
    /// For a thread made without `CLONE_FILES` (bionic's crash-dump helper,
    /// which closes every descriptor it has): the descriptor table not in
    /// use. While the thread runs, its own table is the process's and this
    /// holds the shared one; otherwise the reverse.
    fds: Option<Vec<Option<crate::vfs::Fd>>>,
    /// The number of its current (or last) wait, see [`crate::waits`].
    wait: u64,
    /// It is on a processor right now (see [`smp`]).
    flying: bool,
}

impl Thread {
    /// Could it be given a processor?
    fn ready(&self) -> bool {
        self.state.runnable() && !self.flying
    }

    fn new(tid: u64, cpu: Cpu, clear_tid: u64, mask: u64) -> Self {
        Self { tid, cpu, clear_tid, state: TState::Runnable, mask, pending: 0, alt: AltStack::default(), saved_mask: None, timed_out: false, fds: None, wait: 0, flying: false }
    }
}

/// How a blocked thread goes on.
enum Wake {
    Rerun,
    /// Rerun, reporting that the timeout passed.
    RerunTimedOut,
    Ret(i64),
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
    cred: Cred,
}

/// A process's user and group ids. Files don't check them (the guest owns
/// everything), but programs do: system_server must run as `system`.
#[derive(Clone)]
struct Cred {
    /// Real, effective, saved.
    uid: [u32; 3],
    gid: [u32; 3],
    groups: Vec<u32>,
    /// The file mode creation mask.
    umask: u32,
}

impl Default for Cred {
    fn default() -> Self {
        Cred { uid: [0; 3], gid: [0; 3], groups: Vec::new(), umask: 0o022 }
    }
}

impl Cred {
    /// `setresuid`/`setresgid` on `ids` (u32::MAX: unchanged): root may set
    /// anything, others only values they already hold.
    fn set(ids: &mut [u32; 3], new: [u64; 3], root: bool) -> Result<i64, i64> {
        let new = new.map(|v| v as u32);
        if !root && new.iter().any(|&v| v != u32::MAX && !ids.contains(&v)) {
            return Err(EPERM);
        }
        for (id, v) in ids.iter_mut().zip(new) {
            if v != u32::MAX {
                *id = v;
            }
        }
        Ok(0)
    }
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
    cred: Cred,
    // ---- shared
    /// Threads on several processors.
    smp: smp::Smp,
    procs: Vec<Parked>,
    /// What blocked threads wait for.
    waits: Waits,
    /// `HF_SCHED=check`: verify each switch with a full scan.
    sched_check: bool,
    /// `HF_SCHED=top`: who uses the time.
    top: Option<crate::top::Top>,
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
    /// Urgent threads that ran in a row since the last one in turn.
    urgent_run: u32,
    /// The process and thread index that ran last in turn.
    /// (the usual threads, background threads).
    turn: [(u64, usize); 2],
    /// Turns since a background thread had one.
    low_wait: u32,
    /// `HF_STRACE=<text>`: trace the system calls of programs whose path
    /// contains it.
    trace_exe: Option<String>,
    /// Failed AF_VSOCK connections, by process.
    vsock_tries: std::collections::HashMap<u64, u32>,
    /// Per process: directories it mounted a tmpfs over. There are no mount
    /// namespaces, so the old contents stay; creating what already exists
    /// there succeeds, as it would in the fresh tmpfs (zygote's app data
    /// isolation builds /data/user/0 and friends this way).
    tmpfs_over: std::collections::HashMap<u64, Vec<String>>,
    /// SO_PASSCRED: socket names whose connections carry SCM_CREDENTIALS
    /// (an accepted socket inherits it from its listener), and unnamed
    /// sockets (pid, fd) that asked before `bind`.
    passcred: std::collections::HashSet<String>,
    passcred_unbound: std::collections::HashSet<(u64, i64)>,
    /// `/proc/<pid>/oom_score_adj` of each process that opened or was
    /// given one (lmkd and ActivityManager write them): kept text.
    oom_adj: std::collections::HashMap<u64, crate::memory::ShmRef>,
    /// Traced threads, by id (see [`trace`]).
    traces: BTreeMap<u64, trace::Trace>,
    /// What the open pidfds of each process share: readable once it ends.
    pidfds: std::collections::HashMap<u64, std::rc::Weak<std::cell::RefCell<crate::ipc::EventFd>>>,
    /// The mount namespace each process is in (none: `FIRST_NS`), and the
    /// last one made.
    mnt_ns: std::collections::HashMap<u64, u64>,
    last_ns: u64,
    /// The host's clock starts here, and when to look at the window next.
    started: std::time::Instant,
    input_due: u64,
    /// While the clock keeps time with the host's: a host time and the
    /// guest's at that moment.
    pace: Option<(u64, u64)>,
    /// Android's boot animation has ended: the home screen is up.
    boot_done: bool,
    /// POSIX timers (`timer_create`) of each process, by pid; a timer's id
    /// is its index.
    ptimers: std::collections::HashMap<u64, Vec<Option<PTimer>>>,
    /// Pending signals a timer sent: (pid, thread it is for or 0, signal)
    /// -> (timer id, value, overrun), for the siginfo `rt_sigtimedwait`
    /// returns.
    timer_sigs: std::collections::HashMap<(u64, u64, usize), (i32, u64, i32)>,
}

/// A POSIX timer.
#[derive(Clone, Copy, Debug)]
struct PTimer {
    /// Virtual time it next fires, and its period (0: once).
    next: Option<u64>,
    interval: u64,
    /// CLOCK_REALTIME(_ALARM): absolute times are wall-clock times.
    realtime: bool,
    /// The signal (0: SIGEV_NONE), the thread it goes to (SIGEV_THREAD_ID)
    /// and sigev_value.
    sig: usize,
    tid: Option<u64>,
    value: u64,
    overrun: i32,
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
    // The BPF filesystem (as the policy's genfscon): each top directory
    // that the loader creates has its own type; the rest is fs_bpf.
    if let Some(rest) = path.strip_prefix("/sys/fs/bpf") {
        const DIRS: [&str; 7] = ["loader", "net_private", "net_shared", "netd_readonly", "netd_shared", "tethering", "vendor"];
        let top = rest.trim_start_matches('/').split('/').next().unwrap_or("");
        return match DIRS.contains(&top) && !rest.is_empty() {
            true => format!("u:object_r:fs_bpf_{top}:s0"),
            false => "u:object_r:fs_bpf:s0".into(),
        };
    }
    let name = path.rsplit('/').next().unwrap_or("");
    if path.contains("/bin/") && !name.is_empty() {
        let t: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
        format!("u:object_r:{t}_exec:s0")
    } else {
        "u:object_r:system_file:s0".into()
    }
}

/// What `/proc/<pid>/stat` and `status` say about a process.
struct ProcInfo<'a> {
    pid: u64,
    ppid: u64,
    exe: &'a str,
    threads: usize,
    retired: u64,
    cred: &'a Cred,
    /// Exited, not yet reaped.
    zombie: bool,
    tracer: u64,
}

impl ProcInfo<'_> {
    fn comm(&self) -> String {
        self.exe.rsplit('/').next().unwrap_or("").chars().take(15).collect()
    }

    /// pid (comm) state ppid ... with startstack (field 28) in the main
    /// thread's stack, where bionic looks for it.
    fn stat(&self) -> Vec<u8> {
        let ticks = self.retired * NS_PER_INSN / 10_000_000;
        let mut f = vec!["0".to_string(); 52];
        f[0] = self.pid.to_string();
        f[1] = format!("({})", self.comm());
        f[2] = if self.zombie { "Z" } else { "R" }.into();
        f[3] = self.ppid.to_string();
        f[4] = self.pid.to_string();
        f[5] = self.pid.to_string();
        f[13] = ticks.to_string();
        f[17] = "20".into();
        f[19] = self.threads.to_string();
        f[27] = (ADDR_TOP - PAGE).to_string();
        (f.join(" ") + "\n").into_bytes()
    }

    fn status(&self) -> Vec<u8> {
        let (u, g) = (self.cred.uid, self.cred.gid);
        let state = if self.zombie { "Z (zombie)" } else { "R (running)" };
        format!(
            "Name:\t{}\nState:\t{state}\nTgid:\t{}\nPid:\t{}\nPPid:\t{}\nTracerPid:\t{}\n\
             Uid:\t{}\t{}\t{}\t{}\nGid:\t{}\t{}\t{}\t{}\nThreads:\t{}\nVmRSS:\t   10240 kB\n",
            self.comm(), self.pid, self.pid, self.ppid, self.tracer, u[0], u[1], u[2], u[1], g[0], g[1], g[2], g[1], self.threads
        )
        .into_bytes()
    }
}

/// `HF_BINDER_TID=<tid>`: trace that thread's syscalls and signals.
fn trace_tid(tid: u64) -> bool {
    thread_local!(static T: Option<u64> = std::env::var("HF_BINDER_TID").ok().and_then(|v| v.parse().ok()));
    T.with(|t| *t == Some(tid))
}

use crate::vfs::read_only_fs;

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

const ENETUNREACH: i64 = 101;
const FINIT_MODULE: u64 = 273;

/// `PROT_*` as the processor applies them: there is no write-only memory
/// (Android's graphics buffers are mapped so, then read).
fn guest_prot(p: u64) -> u8 {
    (p & 7) as u8 | if p & 2 != 0 { 1 } else { 0 }
}
const EADDRNOTAVAIL: i64 = 99;
/// The namespaces the system starts with (their inode number).
const FIRST_NS: u64 = 4_026_531_840;
/// `unshare` and `clone`: a new mount namespace.
const CLONE_NEWNS: u64 = 0x2_0000;

/// The lowest address a mapping may have (`vm.mmap_min_addr`).
const MMAP_MIN_ADDR: u64 = 32768;

/// HyperFluid's board properties: added to the ODM partition's, which init
/// loads after the vendor partition's, so they override the device's.
const ODM_BUILD_PROP: &str = "/odm/etc/build.prop";

/// HyperFluid's init actions, added to the end of the image's init.rc.
const INIT_RC: &str = "/system/etc/init/hw/init.rc";
const INIT_RC_EXTRA: &str = "
# HyperFluid: /data is a host directory, not mounted by `mount_all` from the
# device's fstab, so nothing reports it unencrypted. Queue what `mount_all`
# would have (after `boot`): it starts the main class (installd, ...).
on boot
    trigger nonencrypted
";

const PRODUCT_BUILD_PROP: &str = "/product/etc/build.prop";

/// Files HyperFluid extends: the image's contents, then its own lines.
/// (Whole files of its own are the file system's: `Vfs::overlay`.)
fn extended_file(g: &str) -> Option<&'static str> {
    match g {
        PRODUCT_BUILD_PROP => crate::desktop::product_props(crate::device::current().desktop),
        ODM_BUILD_PROP => Some(ODM_PROPS),
        INIT_RC => Some(INIT_RC_EXTRA),
        _ => None,
    }
}
/// Up to Android 14 the APEXes unpacked under /apex are used as they are.
/// Later versions always activate each one (see `loopdev`), and their init
/// starts no service that depends on one until that's done.
const ODM_PROPS_FLAT_APEX: &str = "ro.apex.updatable=false\n";

/// The apps' garbage collector, for images later than Android 14. Their code
/// is compiled for the mark-compact one (`concurrent-copying=false` in each
/// .odex), and the runtime rejects it all when that collector can't run: it
/// moves the heap with `userfaultfd`, which is not here. With this property
/// it says it can without asking the kernel, and compacts while the threads
/// are stopped.
const ODM_PROPS_GC: &str = "ro.dalvik.vm.force_cmc_stw_compaction=true\n";

/// The Android API level in a /system/build.prop.
pub(crate) fn sdk_level(build_prop: &str) -> Option<u32> {
    build_prop.lines().find_map(|l| l.strip_prefix("ro.build.version.sdk="))?.trim().parse().ok()
}

/// `/proc/bootconfig`: the board, whose init script (`init.ranchu.rc`)
/// starts the services that match it, and what that script reads.
const BOOTCONFIG: &str = "\
androidboot.hardware = \"ranchu\"
androidboot.qemu = \"1\"
androidboot.serialno = \"HYPERFLUID0001\"
androidboot.opengles.version = \"196608\"
androidboot.dalvik.vm.heapsize = \"512m\"
androidboot.logcat = \"*:S\"
";

const ODM_PROPS: &str = "\
# HyperFluid board properties.
# /data is a plain host directory: no file-based encryption to unlock
# (vold would set this when mounting /data; zygote starts on it).
ro.crypto.state=unencrypted
# Each app process would mount a fresh tmpfs over /data/user in its own
# mount namespace (app data isolation): there are no mount namespaces here.
persist.zygote.app_data_isolation=false
# Emulated, single-core hardware is slow: Android scales its ANR, service
# start and watchdog timeouts by this.
ro.hw_timeout_multiplier=5
# Graphics go to HyperFluid's host renderer through the goldfish pipe:
# the image's emulation GL driver, OpenGL ES 3.0.
ro.hardware.egl=emulation
ro.opengles.version=196608
# This image starts its USB service only on an emulator (or with USB
# features it doesn't declare); Settings crashes without it.
ro.boot.qemu=1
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
            cred: Cred::default(),
            trace_exe: std::env::var("HF_STRACE").ok().filter(|s| !s.is_empty()),
            vsock_tries: Default::default(),
            tmpfs_over: Default::default(),
            passcred: Default::default(),
            passcred_unbound: Default::default(),
            oom_adj: Default::default(),
            pidfds: Default::default(),
            traces: BTreeMap::new(),
            mnt_ns: Default::default(),
            last_ns: FIRST_NS,
            ptimers: Default::default(),
            started: std::time::Instant::now(),
            input_due: 0,
            pace: None,
            boot_done: false,
            timer_sigs: Default::default(),
            exe: String::new(),
            last_exit: 0,
            sigact: [SigAct::default(); 65],
            sigpend: 0,
            alarm: None,
            ended: None,
            procs: Vec::new(),
            waits: Waits::default(),
            sched_check: std::env::var("HF_SCHED").is_ok_and(|v| v == "check"),
            top: crate::top::Top::new(),
            next_tid: PID + 1,
            rng: 0x9e37_79b9_7f4a_7c15,
            clock,
            wall_base: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64),
            halt: None,
            retired_other: 0,
            trace: false,
            ram,
            slice_used: 0,
            smp: Default::default(),
            urgent_run: 0,
            turn: [(PID, 0); 2],
            low_wait: 0,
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

    /// Print what every waiting thread waits for and where it is: for a
    /// hang (`HF_STALL_DUMP=1`, when a process kills itself with SIGKILL,
    /// as system_server's watchdog does).
    fn stall_dump(&self) {
        use crate::ipc::Ready;
        let now = self.clock.get();
        let left = |d: &Option<u64>| d.map_or("no timeout".into(), |d| format!("{} ms left", (d as i64 - now as i64) / 1_000_000));
        let wait = |w: &Wait| {
            let what = match &w.ready {
                Ready::Always => "always".into(),
                Ready::Pipe(..) => "pipe".into(),
                Ready::Sock { .. } => "socket".into(),
                Ready::Unconnected => "unconnected".into(),
                Ready::Listen(_) => "listener".into(),
                Ready::Event(_) => "eventfd".into(),
                Ready::Timer(_) => "timerfd".into(),
                Ready::Signal(_) => "signalfd".into(),
                Ready::Epoll(_) => "epoll".into(),
                Ready::Binder(c, p, t) => format!("binder ({})", c.describe(*p, *t)),
                Ready::Gpu(_) => "gpu".into(),
                Ready::Bt(_) => "bluetooth".into(),
                Ready::Fuse(_) => "fuse".into(),
                Ready::Watch(_) => "inotify".into(),
                Ready::Net(n) => format!("internet {:?}", n.borrow().peer()),
                Ready::Input(_) => "input".into(),
                Ready::Snd(..) => "sound".into(),
            };
            format!("{what} want {:#x} have {:#x}", w.events, w.ready.revents())
        };
        let all = std::iter::once((self.pid, &self.exe, &self.m, &self.threads, self.cur)).chain(self.procs.iter().filter(|p| p.ended.is_none()).map(|p| (p.pid, &p.exe, &p.m, &p.threads, p.cur)));
        for (pid, exe, m, threads, cur) in all {
            eprintln!("[stall] process {pid} {exe}");
            for (i, t) in threads.iter().enumerate() {
                let cpu = if i == cur { &m.cpu } else { &t.cpu };
                let state = match &t.state {
                    TState::Dead => continue,
                    TState::Runnable => "runnable".into(),
                    TState::Futex { addr, deadline, .. } => format!("futex {addr:#x} = {:x?} next {:x?} shared {} {}", m.mem.read(*addr, 2), (1..9).map(|k| m.mem.read(addr + 4 * k, 2).unwrap_or(0)).collect::<Vec<_>>(), m.mem.shared_key(*addr).is_some(), left(deadline)),
                    TState::Blocked(Block::Io(w)) => wait(w),
                    TState::Blocked(Block::Poll { waits, deadline }) => format!("poll {:?} {}", waits.iter().map(wait).collect::<Vec<_>>(), left(deadline)),
                    TState::Blocked(Block::Sleep(d)) => format!("sleep {}", left(&Some(*d))),
                    TState::Blocked(_) => "child or signal".into(),
                    TState::Stopped { .. } => "traced, stopped".into(),
                };
                // No frame pointers in most libraries: return addresses are
                // the stack words that point into mapped code.
                let mut at = vec![m.mem.symbolize(cpu.pc)];
                let sp = cpu.sp() & !7;
                for k in 0..400 {
                    let Ok(v) = m.mem.read(sp + k * 8, 3) else { break };
                    if at.len() < 14 && m.mem.prot_at(v).is_some_and(|p| p & crate::memory::PROT_X != 0) {
                        let s = m.mem.symbolize(v);
                        at.push(s.rsplit('/').next().unwrap_or("").into());
                    }
                }
                eprintln!("[stall]   {} {state} @ {}", t.tid, at.join(" "));
            }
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
        self.m.park_fp();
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
        std::mem::swap(&mut self.cred, &mut p.cred);
        // (The one leaving may have runnable threads: `pick_next` looks.)
        self.waits.runnable.insert(p.pid);
        self.waits.runnable.remove(&self.pid);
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
            if let Some(r) = p.vfs.own_root() {
                crate::shaders::start(r);
                #[cfg(windows)]
                let _ = crate::frame::MAP_FILE.set(r.join("keymap.txt"));
                crate::desktop::booting(r, crate::device::current().desktop, crate::desktop::theme());
            }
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
        let x64 = self.m.cpu.arch == Arch::X64;
        let platform = cstr(&mut self.m, if x64 { "x86_64" } else { "aarch64" })?;
        let random: [u8; 16] = std::array::from_fn(|_| self.next_random() as u8);
        let random_at = push(&mut self.m, &random)?;
        let execfn = argv.first().copied().unwrap_or(0);

        use auxv::*;
        // The vDSO (see crate::vdso); HF_VDSO=0 leaves it out.
        let vdso = (x64 && std::env::var("HF_VDSO").as_deref() != Ok("0")).then(|| self.alloc_mmap(crate::vdso::SIZE)).flatten();
        if let Some(at) = vdso {
            let mem = &self.m.mem;
            mem.map_shared(at, PAGE, PROT_R, crate::vdso::object(), 0);
            mem.map_file(at + PAGE, PAGE, PROT_R | crate::memory::PROT_X, crate::vdso::object(), PAGE); // (private)
            mem.name(at, PAGE, "[vvar]", 0);
            mem.name(at + PAGE, PAGE, "[vdso]", 0);
        }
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
            // x86-64: CPUID leaf 1 EDX, as Linux reports it.
            (AT_HWCAP, if x64 { 0x178b_fbff } else { HWCAP_FP | HWCAP_ASIMD | HWCAP_PMULL | HWCAP_CRC32 }),
            (AT_CLKTCK, 100),
            (AT_SECURE, 0),
            (AT_RANDOM, random_at),
            (AT_EXECFN, execfn),
            (if vdso.is_some() { AT_SYSINFO_EHDR } else { AT_NULL }, vdso.map_or(0, |at| at + PAGE)),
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
        self.m.park_fp();
        std::mem::swap(&mut self.m.cpu, &mut self.threads[self.cur].cpu);
        std::mem::swap(&mut self.m.cpu, &mut self.threads[j].cpu);
        if let Some(t) = self.threads[self.cur].fds.as_mut() {
            self.vfs.swap_fds(t); // the shared table back
        }
        if let Some(t) = self.threads[j].fds.as_mut() {
            self.vfs.swap_fds(t); // the thread's own
        }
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
                for (tid, stopped) in self.tracees(waiter, *want) {
                    if stopped {
                        return true;
                    }
                    any |= self.traced_lives(tid);
                }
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

    /// The running thread waits from now on.
    fn park(&mut self, state: TState) -> Flow {
        let th = &mut self.threads[self.cur];
        th.state = state;
        th.wait = self.waits.begin(th.tid);
        self.waits.fresh.push((self.pid, th.tid, th.wait));
        Flow::Switch
    }

    /// Where the thread of a wait is, if it is still in that wait: the
    /// parked process (None: the running one) and the thread's index.
    fn waiting(&self, &(pid, tid, wait): &Entry) -> Option<(Option<usize>, usize)> {
        let (k, threads) = if pid == self.pid {
            (None, &self.threads)
        } else {
            let k = self.procs.iter().position(|p| p.pid == pid)?;
            (Some(k), &self.procs[k].threads)
        };
        let t = threads.iter().position(|t| t.tid == tid)?;
        (threads[t].wait == wait && matches!(threads[t].state, TState::Blocked(_) | TState::Futex { .. })).then_some((k, t))
    }

    /// Whether thread `t` of process `k` can go on, and how.
    fn wake_for(&self, k: Option<usize>, t: usize) -> Option<Wake> {
        let (pid, th, sigpend, sigact) = match k {
            None => (self.pid, &self.threads[t], self.sigpend, &self.sigact),
            Some(k) => {
                let p = &self.procs[k];
                (p.pid, &p.threads[t], p.sigpend, &p.sigact)
            }
        };
        let now = self.clock.get();
        let due = |d: &Option<u64>| d.is_some_and(|d| now >= d);
        // A caught, unblocked signal interrupts any wait (SA_RESTART
        // reruns I/O and wait4 after the handler, as on Linux).
        // A wait that is already satisfied completes first (the
        // signal is then delivered on the way out), as on Linux.
        let sig = deliverable(th, sigpend, sigact);
        match (&th.state, sig) {
            (TState::Blocked(b), _) if self.block_ready(pid, b) => Some(Wake::Rerun),
            (TState::Blocked(Block::SigWait { set, .. }), _) if (th.pending | sigpend) & set != 0 => Some(Wake::Rerun),
            (TState::Blocked(Block::SigWait { deadline, .. }), _) if due(deadline) => Some(Wake::Ret(-EAGAIN)),
            (TState::Blocked(Block::Sleep(d)), _) if now >= *d => Some(Wake::Ret(0)),
            (TState::Blocked(Block::Poll { deadline, .. }), _) if due(deadline) => Some(Wake::RerunTimedOut),
            (TState::Futex { deadline, .. }, _) if due(deadline) => Some(Wake::Ret(-ETIMEDOUT)),
            // Sleeps, polls and futex waits are never restarted.
            (TState::Blocked(Block::Signal | Block::Sleep(_) | Block::Poll { .. }), Some(_)) | (TState::Futex { .. }, Some(_)) => Some(Wake::Ret(-EINTR)),
            (TState::Blocked(_), Some(s)) if sigact[s].flags & SA_RESTART != 0 => Some(Wake::Rerun),
            (TState::Blocked(_), Some(_)) => Some(Wake::Ret(-EINTR)),
            _ => None,
        }
    }

    /// What the wait of thread `t` of process `k` depends on.
    fn needs(&self, k: Option<usize>, t: usize) -> Needs {
        let th = k.map_or(&self.threads, |k| &self.procs[k].threads);
        let now = self.clock.get();
        let mut n = Needs::default();
        match &th[t].state {
            TState::Futex { deadline, .. } | TState::Blocked(Block::SigWait { deadline, .. }) => n.deadlines.extend(deadline),
            TState::Blocked(Block::Sleep(d)) => n.deadlines.push(*d),
            TState::Blocked(Block::Io(w)) => w.ready.needs(now, &mut n),
            TState::Blocked(Block::Poll { waits, deadline }) => {
                n.deadlines.extend(deadline);
                waits.iter().for_each(|w| w.ready.needs(now, &mut n));
            }
            // (Few threads wait for children.)
            TState::Blocked(Block::Child(_)) => n.always = true,
            TState::Blocked(Block::Signal) | TState::Runnable | TState::Stopped { .. } | TState::Dead => {}
        }
        n
    }

    /// Look at a wait: Some(true) if it is over (the thread is runnable
    /// now), Some(false) if it goes on, None if it was over already.
    fn look(&mut self, w: &mut Waits, e: &Entry) -> Option<bool> {
        if !w.current(e) {
            return None;
        }
        let (k, t) = self.waiting(e)?;
        let Some(wake) = self.wake_for(k, t) else { return Some(false) };
        self.wake(w, k, t, wake);
        Some(true)
    }

    fn wake(&mut self, w: &mut Waits, k: Option<usize>, t: usize, wake: Wake) {
        let (m, threads, cur) = match k {
            None => (&mut self.m, &mut self.threads, self.cur),
            Some(k) => {
                let p = &mut self.procs[k];
                w.runnable.insert(p.pid);
                (&mut p.m, &mut p.threads, p.cur)
            }
        };
        let th = &mut threads[t];
        th.state = TState::Runnable;
        self.smp.woke = true;
        let cpu = if t == cur { &mut m.cpu } else { &mut th.cpu };
        match wake {
            Wake::Rerun => cpu.pc -= cpu.syscall_len(),
            Wake::RerunTimedOut => {
                cpu.pc -= cpu.syscall_len();
                th.timed_out = true;
            }
            Wake::Ret(v) => cpu.x[0] = v as u64,
        }
    }

    /// Make every thread whose wait is over runnable: its syscall reruns,
    /// or returns a result (EINTR, ETIMEDOUT, 0 for a finished sleep).
    /// Only waits that may be over are looked at (see [`crate::waits`]).
    fn wake_ready(&mut self) {
        let mut w = std::mem::take(&mut self.waits);
        let now = self.clock.get();
        loop {
            // (Looking can cause changes: binder finishes what it put off.)
            let changes = crate::waits::take_changed();
            if changes.is_empty() {
                break;
            }
            for (key, reshaped) in changes {
                let mut v = w.take(key);
                v.retain(|e| match self.look(&mut w, e) {
                    Some(false) if reshaped => {
                        // It may depend on other things now: start over.
                        let (k, t) = self.waiting(e).unwrap();
                        let e = (e.0, e.1, w.begin(e.1));
                        match k {
                            None => self.threads[t].wait = e.2,
                            Some(k) => self.procs[k].threads[t].wait = e.2,
                        }
                        w.register(e, self.needs(k, t));
                        false
                    }
                    r => r == Some(false),
                });
                w.put_back(key, v);
            }
        }
        for pid in std::mem::take(&mut w.poked) {
            let threads = if pid == self.pid { Some(&self.threads) } else { self.procs.iter().find(|p| p.pid == pid).map(|p| &p.threads) };
            let all: Vec<Entry> = threads.into_iter().flatten().map(|t| (pid, t.tid, t.wait)).collect();
            for e in all {
                self.look(&mut w, &e);
            }
        }
        while let Some(e) = w.pop_due(now) {
            self.look(&mut w, &e);
        }
        let mut v = std::mem::take(&mut w.always);
        v.retain(|e| self.look(&mut w, e) == Some(false));
        w.always = v;
        for e in std::mem::take(&mut w.fresh) {
            if self.look(&mut w, &e) == Some(false) {
                let (k, t) = self.waiting(&e).unwrap();
                w.register(e, self.needs(k, t));
            }
        }
        if self.sched_check {
            self.check_wakes(&mut w);
        }
        self.waits = w;
    }

    /// `HF_SCHED=check`: look at every thread, and report what was missed.
    fn check_wakes(&mut self, w: &mut Waits) {
        for k in std::iter::once(None).chain((0..self.procs.len()).map(Some)) {
            let n = k.map_or(&self.threads, |k| &self.procs[k].threads).len();
            for t in 0..n {
                if let Some(wake) = self.wake_for(k, t) {
                    // (The host's network doesn't wait for this check: what
                    // came just now is told next time.)
                    if crate::inet::news() {
                        return;
                    }
                    let (pid, th) = k.map_or_else(|| (self.pid, &self.threads[t]), |k| (self.procs[k].pid, &self.procs[k].threads[t]));
                    let what = match &th.state {
                        TState::Futex { .. } => "futex".to_string(),
                        TState::Blocked(Block::Io(w)) => format!("io {}", w.ready.kind()),
                        TState::Blocked(Block::Poll { waits, .. }) => format!("poll {:?}", waits.iter().map(|w| w.ready.kind()).collect::<Vec<_>>()),
                        _ => "sleep, child or signal".into(),
                    };
                    eprintln!("[sched] MISSED WAKE: thread {} of {pid}, {what}", th.tid);
                    self.wake(w, k, t, wake);
                }
            }
            if let Some(p) = k.map(|k| &self.procs[k]) {
                if p.threads.iter().any(|t| t.state.runnable()) && !w.runnable.contains(&p.pid) {
                    eprintln!("[sched] MISSED PROCESS: {} can run", p.pid);
                    w.runnable.insert(p.pid);
                }
            }
        }
    }

    /// The earliest virtual time at which something waiting becomes ready
    /// by itself: a sleep, a timeout, an armed timer, an alarm.
    fn next_deadline(&mut self) -> Option<u64> {
        let mut w = std::mem::take(&mut self.waits);
        let d = w.first_due(|e| self.waiting(e).is_some());
        let d = [d, w.alarm, self.timers_due()].into_iter().flatten().min();
        self.waits = w;
        if self.sched_check {
            let now = self.clock.get();
            let full = self.full_deadline().filter(|&f| f > now);
            if full.is_some_and(|f| d.is_none_or(|d| f < d)) {
                eprintln!("[sched] MISSED DEADLINE: {full:?}, not {d:?} (now {now})");
                return full;
            }
        }
        d
    }

    /// [`Process::next_deadline`] from a look at every thread.
    fn full_deadline(&self) -> Option<u64> {
        let all = std::iter::once((&self.threads, self.alarm)).chain(self.procs.iter().filter(|p| p.ended.is_none()).map(|p| (&p.threads, p.alarm)));
        let mut best: Option<u64> = None;
        let mut see = |d: Option<u64>| {
            if let Some(d) = d.filter(|&d| d > self.clock.get()) {
                best = Some(best.map_or(d, |b| b.min(d)));
            }
        };
        see(self.timers_due());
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

    /// When the next POSIX timer fires.
    fn timers_due(&self) -> Option<u64> {
        self.ptimers.values().flatten().flatten().filter_map(|t| t.next).min()
    }

    /// Send the signals of POSIX timers that are due.
    fn fire_timers(&mut self) {
        let now = self.clock.get();
        if self.timers_due().is_none_or(|d| now < d) {
            return;
        }
        let mut due = Vec::new();
        for (&pid, list) in self.ptimers.iter_mut() {
            for (id, t) in list.iter_mut().enumerate() {
                let Some(t) = t else { continue };
                let Some(d) = t.next.filter(|&d| d <= now) else { continue };
                let missed = if t.interval > 0 { (now - d) / t.interval } else { 0 };
                t.next = (t.interval > 0).then(|| d + t.interval * (1 + missed));
                t.overrun = missed.min(i32::MAX as u64) as i32;
                if t.sig != 0 {
                    due.push((pid, t.tid, t.sig, id as i32, t.value, t.overrun));
                }
            }
        }
        for (pid, tid, sig, id, value, overrun) in due {
            // (Nothing is sent for a thread that is gone.)
            let Some(&mut before) = self.pending_of(pid, tid) else { continue };
            if let f @ (Flow::Exit(_) | Flow::Signal(_)) = self.signal(pid, tid, sig) {
                self.halt = Some(f);
            }
            // One that was pending already keeps its sender.
            if before & bit(sig) == 0 && self.pending_of(pid, tid).is_some_and(|p| *p & bit(sig) != 0) {
                self.timer_sigs.insert((pid, tid.unwrap_or(0), sig), (id, value, overrun));
            }
        }
    }

    /// The pending signals of thread `tid` of process `pid`, or of the
    /// process as a whole.
    fn pending_of(&mut self, pid: u64, tid: Option<u64>) -> Option<&mut u64> {
        let (threads, sigpend) = if pid == self.pid {
            (&mut self.threads, &mut self.sigpend)
        } else {
            let p = self.procs.iter_mut().find(|p| p.pid == pid && p.ended.is_none())?;
            (&mut p.threads, &mut p.sigpend)
        };
        match tid {
            Some(t) => threads.iter_mut().find(|th| th.tid == t && !matches!(th.state, TState::Dead)).map(|th| &mut th.pending),
            None => Some(sigpend),
        }
    }

    /// Forget the timers of process `pid` (it ended or runs a new program).
    fn drop_timers(&mut self, pid: u64) {
        self.ptimers.remove(&pid);
        self.timer_sigs.retain(|k, _| k.0 != pid);
    }

    /// timer_create / timer_settime / timer_gettime / timer_getoverrun /
    /// timer_delete.
    fn posix_timer(&mut self, n: u64, a: [u64; 6]) -> Result<i64, i64> {
        let pid = self.pid;
        let get = |s: &mut Self, id: u64| -> Result<PTimer, i64> {
            s.ptimers.get(&pid).and_then(|l| l.get(id as usize)).copied().flatten().ok_or(EINVAL)
        };
        match n {
            nr::TIMER_CREATE => {
                let realtime = match a[0] {
                    0 | 8 => true,      // REALTIME(_ALARM)
                    1 | 7 | 9 => false, // MONOTONIC, BOOTTIME(_ALARM)
                    _ => return Err(EINVAL),
                };
                let list = self.ptimers.entry(pid).or_default();
                let id = list.iter().position(Option::is_none).unwrap_or(list.len());
                // struct sigevent: value, signo, notify, then _tid.
                let (value, sig, notify, tid) = if a[1] == 0 {
                    (id as u64, SIGALRM, 0, 0)
                } else {
                    let b = self.read_bytes(a[1], 20)?;
                    let i = |k: usize| i32::from_le_bytes(b[k..k + 4].try_into().unwrap());
                    (u64::from_le_bytes(b[0..8].try_into().unwrap()), i(8) as usize, i(12), i(16))
                };
                let (sig, tid) = match notify {
                    0 if (1..=64).contains(&sig) => (sig, None), // SIGEV_SIGNAL
                    1 => (0, None),                              // SIGEV_NONE
                    4 if (1..=64).contains(&sig) => {
                        // SIGEV_THREAD_ID: a thread of this process.
                        let t = tid as u64;
                        if !self.threads.iter().any(|th| th.tid == t && !matches!(th.state, TState::Dead)) {
                            return Err(EINVAL);
                        }
                        (sig, Some(t))
                    }
                    _ => return Err(EINVAL),
                };
                self.write_bytes(a[2], &(id as i32).to_le_bytes())?;
                let t = PTimer { next: None, interval: 0, realtime, sig, tid, value, overrun: 0 };
                let list = self.ptimers.entry(pid).or_default();
                if id == list.len() {
                    list.push(Some(t));
                } else {
                    list[id] = Some(t);
                }
                Ok(0)
            }
            nr::TIMER_SETTIME | nr::TIMER_GETTIME => {
                let mut t = get(self, a[0])?;
                let now = self.clock.get();
                let (old_ptr, prev) = (if n == nr::TIMER_GETTIME { a[1] } else { a[3] }, (t.interval, t.next.map_or(0, |d| d.saturating_sub(now).max(1))));
                if n == nr::TIMER_SETTIME {
                    let interval = self.read_timespec(a[2])?.ok_or(EFAULT)?;
                    let value = self.read_timespec(a[2] + 16)?.ok_or(EFAULT)?;
                    t.interval = interval;
                    t.next = if value == 0 {
                        None
                    } else if a[1] & 1 != 0 {
                        // TIMER_ABSTIME: on the timer's own clock.
                        let at = if t.realtime { value.saturating_sub(self.clock_ns(0) - now) } else { value };
                        Some(at.max(now))
                    } else {
                        Some(now.saturating_add(value))
                    };
                    t.overrun = 0;
                    self.ptimers.get_mut(&pid).unwrap()[a[0] as usize] = Some(t);
                }
                if old_ptr != 0 {
                    self.write_timespec(old_ptr, prev.0)?;
                    self.write_timespec(old_ptr + 16, prev.1)?;
                }
                Ok(0)
            }
            nr::TIMER_GETOVERRUN => Ok(get(self, a[0])?.overrun as i64),
            _ => {
                let t = get(self, a[0])?;
                self.ptimers.get_mut(&pid).unwrap()[a[0] as usize] = None;
                // A signal of its that nobody took yet goes with it.
                let k = (pid, t.tid.unwrap_or(0), t.sig);
                if self.timer_sigs.get(&k).is_some_and(|s| s.0 as u64 == a[0]) {
                    self.timer_sigs.remove(&k);
                    if let Some(p) = self.pending_of(pid, t.tid) {
                        *p &= !bit(t.sig);
                    }
                }
                Ok(0)
            }
        }
    }

    /// Send SIGALRM to every process whose `setitimer` alarm is due.
    fn fire_alarms(&mut self) {
        self.fire_timers();
        let now = self.clock.get();
        if self.waits.alarm.is_none_or(|d| now < d) {
            return;
        }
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
        self.waits.alarm = self.procs.iter().filter(|p| p.ended.is_none()).filter_map(|p| p.alarm).chain(self.alarm).map(|a| a.0).min();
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
        if !crate::hv::stats::on() {
            return self.reschedule();
        }
        let t0 = std::time::Instant::now();
        let r = self.reschedule();
        crate::hv::stats::add(&crate::hv::stats::SCHED, 1);
        crate::hv::stats::add(&crate::hv::stats::SCHED_NS, t0.elapsed().as_nanos() as u64);
        r
    }

    fn reschedule(&mut self) -> bool {
        self.slice_used = 0;
        if let Some(t) = &mut self.top {
            t.stop();
            if let Some(s) = t.report() {
                eprintln!("{s}");
            }
        }
        if crate::snd::playing(self.clock.get()) {
            self.keep_pace();
        }
        loop {
            if self.host_input() {
                self.halt = Some(Flow::Exit(0)); // the window was closed
            }
            self.fire_alarms();
            if self.halt.is_some() {
                return true; // the run loop ends the run
            }
            let t0 = crate::hv::stats::on().then(std::time::Instant::now);
            crate::inet::poll();
            self.wake_ready();
            if let Some(t0) = t0 {
                crate::hv::stats::add(&crate::hv::stats::WAKE, 1);
                crate::hv::stats::add(&crate::hv::stats::WAKE_NS, t0.elapsed().as_nanos() as u64);
            }
            if self.pick_next() {
                let tid = self.tid();
                if let Some(t) = &mut self.top {
                    t.start(tid, &self.exe, self.urgent_run > 0);
                }
                return true;
            }
            let next = self.next_deadline();
            let t0 = std::time::Instant::now();
            if !self.idle(next) {
                return false;
            }
            if let Some(t) = &mut self.top {
                t.idled(t0.elapsed());
            }
        }
    }

    fn pick_next(&mut self) -> bool {
        let urgent = if self.urgent_run < URGENT_RUN { self.pick_urgent() } else { None };
        let pick = match urgent {
            Some(p) => {
                self.urgent_run += 1;
                Some(p)
            }
            None => {
                // Background threads get one turn in so many, or what is left.
                let low = self.low_wait >= LOW_WAIT;
                let p = self.pick_in_turn(low).map(|p| (p, low));
                let p = p.or_else(|| self.pick_in_turn(!low).map(|p| (p, !low)));
                self.urgent_run = 0;
                p.map(|((k, t), low)| {
                    self.low_wait = if low { 0 } else { self.low_wait + 1 };
                    self.turn[low as usize] = (k.map_or(self.pid, |k| self.procs[k].pid), t);
                    (k, t)
                })
            }
        };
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

    /// Where process `pid` is: `Some(None)` is the running one.
    fn proc_at(&self, pid: u64) -> Option<Option<usize>> {
        if pid == self.pid {
            return Some(None);
        }
        self.procs.iter().position(|p| p.pid == pid).map(Some)
    }

    /// A runnable thread that Android marked as urgent (sound, mostly: it
    /// has to be done within milliseconds). The highest priority goes
    /// first; equals take turns.
    fn pick_urgent(&mut self) -> Option<(Option<usize>, usize)> {
        for i in 0..self.waits.urgent.len() {
            let (pid, tid) = self.waits.urgent[i];
            if pid != self.pid && !self.waits.runnable.contains(&pid) {
                continue;
            }
            let Some(k) = self.proc_at(pid) else { continue };
            let threads = k.map_or(&self.threads, |k| &self.procs[k].threads);
            if let Some(t) = threads.iter().position(|t| t.tid == tid && t.ready()) {
                self.waits.urgent_ran(i);
                return Some((k, t));
            }
        }
        None
    }

    /// Everyone in turn: the later threads of the process that had the last
    /// turn, the other processes, then that process from its first thread.
    /// Background threads (`low`) and the others take turns separately.
    fn pick_in_turn(&mut self, low: bool) -> Option<(Option<usize>, usize)> {
        let (turn, last) = self.turn[low as usize];
        let find = |s: &Self, k: Option<usize>, r: std::ops::Range<usize>| {
            let (pid, threads) = k.map_or((s.pid, &s.threads), |k| (s.procs[k].pid, &s.procs[k].threads));
            let behind = s.in_background(pid);
            let ready = |t: &Thread| t.ready() && (s.waits.prio(t.tid).background(behind) && !crate::waits::lifted(pid, t.tid)) == low;
            let mut r = r.start.min(threads.len())..r.end.min(threads.len());
            r.find(|&t| ready(&threads[t])).map(|t| (k, t))
        };
        let home = self.proc_at(turn);
        if let Some(p) = home.and_then(|k| find(self, k, last + 1..usize::MAX)) {
            return Some(p);
        }
        // (The running process is not in the list of parked ones.)
        let mut order: Vec<u64> = self.waits.runnable.range(turn + 1..).chain(self.waits.runnable.range(..turn)).copied().collect();
        if turn != self.pid {
            let key = |p: u64| (p < turn, p);
            let at = order.partition_point(|&p| key(p) < key(self.pid));
            order.insert(at, self.pid);
        }
        for pid in order {
            let Some(k) = self.proc_at(pid) else {
                self.waits.runnable.remove(&pid);
                continue;
            };
            if let Some(p) = find(self, k, 0..usize::MAX) {
                return Some(p);
            }
            if k.is_some_and(|k| !self.procs[k].threads.iter().any(|t| t.state.runnable())) {
                self.waits.runnable.remove(&pid);
            }
        }
        home.and_then(|k| find(self, k, 0..last + 1))
    }

    /// Does Android count process `pid` as a background one?
    fn in_background(&self, pid: u64) -> bool {
        self.oom_adj.get(&pid).is_some_and(|s| {
            let mut b = [0; 8];
            let n = s.borrow().read_at(0, &mut b);
            let v = b[..n].iter().take_while(|c| c.is_ascii_digit()).fold(0, |v, c| v * 10 + (c - b'0') as u32);
            v > PERCEPTIBLE // (none for a negative one)
        })
    }

    /// The process that has thread `tid`.
    fn pid_of(&self, tid: u64) -> Option<u64> {
        let has = |ts: &[Thread]| ts.iter().any(|t| t.tid == tid && !matches!(t.state, TState::Dead));
        if has(&self.threads) {
            return Some(self.pid);
        }
        self.procs.iter().find(|p| has(&p.threads)).map(|p| p.pid)
    }

    /// The priority calls. A real-time policy or a very low nice value makes
    /// a thread urgent (see [`Waits::set_prio`]); other values are only kept.
    fn priority(&mut self, n: u64, a: [u64; 6]) -> Result<i64, i64> {
        let by_who = matches!(n, nr::SETPRIORITY | nr::GETPRIORITY);
        if by_who && a[0] != 0 {
            return Ok(if n == nr::GETPRIORITY { 20 } else { 0 }); // a group or a user
        }
        let tid = match if by_who { a[1] } else { a[0] } as u32 {
            0 => self.tid(),
            t => t as u64,
        };
        let mut p = self.waits.prio(tid);
        match n {
            nr::GETPRIORITY => return Ok(20 - p.nice as i64),
            nr::SCHED_GETSCHEDULER => return Ok(p.policy as i64),
            nr::SCHED_GETPARAM => return self.write_bytes(a[1], &(p.rt as i32).to_le_bytes()).map(|_| 0),
            nr::SETPRIORITY => p.nice = (a[2] as i32).clamp(-20, 19) as i8,
            nr::SCHED_SETPARAM => p.rt = self.read_u32(a[1])?.min(99) as u8,
            _ => {
                p.policy = (a[1] & 0xf) as u8; // (without SCHED_RESET_ON_FORK)
                p.rt = self.read_u32(a[2])?.min(99) as u8;
            }
        }
        if let Some(pid) = self.pid_of(tid) {
            self.waits.set_prio(pid, tid, p);
        }
        Ok(0)
    }

    fn live_threads(&self) -> usize {
        self.threads.iter().filter(|t| !matches!(t.state, TState::Dead)).count()
    }

    /// Block the current thread until `b` is ready; the syscall then reruns.
    fn block(&mut self, b: Block) -> Flow {
        self.park(TState::Blocked(b))
    }

    /// End the running process. The first process ending ends the run;
    /// any other becomes a zombie until its parent reaps it with `wait4`.
    fn exit_process(&mut self, how: Term) -> Flow {
        self.land(self.pid);
        self.drop_timers(self.pid);
        self.boot_done |= self.exe.ends_with("/bootanimation");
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
        self.pidfd_ended(self.pid);
        self.trace_ended();
        let parent = self.ppid;
        if let Some(p) = self.procs.iter_mut().find(|p| p.pid == parent && p.ended.is_none()) {
            if p.sigact[SIGCHLD].caught() {
                p.sigpend |= bit(SIGCHLD);
                self.waits.poked.push(parent);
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
            self.waits.forget(t.tid);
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
        self.land(pid);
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
                    self.threads[t].state = TState::Runnable; self.smp.woke = true;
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
                            p.threads[t].state = TState::Runnable; self.smp.woke = true;
                            self.waits.runnable.insert(p.pid);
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
                    self.threads[t].state = TState::Runnable; self.smp.woke = true;
                    self.set_ret(t, 0);
                }
            }
        }
        for p in self.procs.iter_mut().filter(|p| p.ended.is_none()) {
            for t in 0..p.threads.len() {
                if let TState::Futex { addr, .. } = p.threads[t].state {
                    if p.m.mem.shared_key(addr).is_some() {
                        p.threads[t].state = TState::Runnable; self.smp.woke = true;
                        self.waits.runnable.insert(p.pid);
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
        if crate::hv::cpus() > 1 {
            return self.run_smp(out, budget);
        }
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
                    if self.x64() {
                        crate::vdso::set_now(self.clock.get(), self.wall_base);
                    }
                    let res = self.m.run(budget.min(SLICE - self.slice_used.min(SLICE - 1)));
                    let ran = self.m.retired - start;
                    self.slice_used += ran;
                    budget = budget.saturating_sub(ran);
                    self.clock.set(self.clock.get() + ran * NS_PER_INSN);
                    if matches!(res, Ok(Exit::Limit)) {
                        self.schedule();
                        continue;
                    }
                    match self.stopped(out, res) {
                        Ok(flow) => flow,
                        Err(end) => return end,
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

    /// See to what the running thread stopped for; an error ends the run.
    fn stopped(&mut self, out: &mut dyn Write, res: Result<Exit, Fault>) -> Result<Flow, Result<Outcome, Fault>> {
        Ok(match res {
            Ok(Exit::Svc(_)) => {
                let tr = trace_tid(self.tid());
                let (nr, a0, a1, pc) = (self.m.cpu.x[0], self.m.cpu.x[7], self.m.cpu.x[6], self.m.cpu.pc);
                let t0 = crate::hv::stats::on().then(std::time::Instant::now);
                let flow = self.syscall(out);
                if let Some(t0) = t0 {
                    let failed = matches!(flow, Flow::Ret(r) if r < 0);
                    crate::hv::stats::syscall(nr + if failed { 512 } else { 0 }, t0.elapsed().as_nanos() as u64);
                }
                if tr {
                    let r = match &flow { Flow::Ret(r) | Flow::Yield(r) => r.to_string(), Flow::Switch => "block".into(), _ => "other".into() };
                    eprintln!("[sys {}] nr {nr} ({a0:#x}, {a1:#x}) pc {pc:#x} -> {r}", self.tid());
                }
                flow
            }
            Err(f) => match self.fault(f) {
                Some(flow) => flow,
                None => return Err(Err(f)),
            },
            // A trap in a child process kills just that process.
            Ok(_) if self.pid != PID => self.exit_process(Term::Sig(SIGTRAP as i32)),
            Ok(other) => return Err(Ok(Outcome::Stopped(other))),
        })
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
        let to_thread = th.pending & b != 0;
        self.timer_sigs.remove(&(self.pid, if to_thread { th.tid } else { 0 }, sig));
        if to_thread {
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
        if trace_tid(self.tid()) {
            eprintln!("[sys {}] signal {sig} at pc {:#x} rax {:#x} flags {:#x}", self.tid(), self.m.cpu.pc, self.m.cpu.x[0], act.flags);
        }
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
        if act.flags & SA_RESTORER == 0 && !self.x64() {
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
        // HF_FAULTS=1: every fault; =wild: only bad addresses that aren't
        // near null (ART turns those into NullPointerExceptions).
        let wild = !matches!(f, Fault::Unmapped { addr, .. } if addr < 1 << 16);
        if self.trace || std::env::var_os("HF_FAULTS").is_some_and(|v| v != "wild" || wild) {
            eprintln!("[strace {}] fault in {}: {f}", self.tid(), self.exe);
            let c = &self.m.cpu;
            eprintln!("[strace {}] registers {:x?} insn {:x?}", self.tid(), &c.x[..18], self.m.mem.read(c.pc, 3));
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
        let (n, a) = if self.x64() {
            // rax; rdi, rsi, rdx, r10, r8, r9. The kernel's `syscall`
            // leaves the return address in rcx and rflags in r11.
            let c = &mut self.m.cpu;
            c.x[1] = c.pc;
            c.x[11] = c.x[16];
            crate::x86abi::syscall(c.x[0], [c.x[7], c.x[6], c.x[2], c.x[10], c.x[8], c.x[9]])
        } else {
            (self.m.cpu.x[8], std::array::from_fn(|i| self.m.cpu.x[i]))
        };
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
        if self.trace || self.trace_exe.as_ref().is_some_and(|s| self.exe.contains(s.as_str())) {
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

    /// Whether the running program is x86-64 (on the hypervisor).
    fn x64(&self) -> bool {
        self.m.cpu.arch == Arch::X64
    }

    /// A `struct stat` in the running program's layout.
    fn stat_out(&self, st: &crate::vfs::Stat) -> Vec<u8> {
        let b = st.to_bytes();
        if self.x64() {
            crate::x86abi::stat_bytes(&b)
        } else {
            b.to_vec()
        }
    }

    /// The x86-64 calls with no generic counterpart.
    fn dispatch_x86(&mut self, n: u64, a: [u64; 6], out: &mut dyn Write) -> Flow {
        use crate::x86abi::*;
        let r = |v: Result<i64, i64>| Flow::Ret(v.unwrap_or_else(|e| -e));
        match n {
            X_ARCH_PRCTL => r(match a[0] {
                0x1001 => {
                    self.m.cpu.x[17] = a[1]; // ARCH_SET_GS
                    Ok(0)
                }
                0x1002 => {
                    self.m.cpu.tpidr_el0 = a[1]; // ARCH_SET_FS
                    Ok(0)
                }
                0x1003 => self.write_bytes(a[1], &self.m.cpu.tpidr_el0.to_le_bytes()).map(|_| 0),
                0x1004 => self.write_bytes(a[1], &self.m.cpu.x[17].to_le_bytes()).map(|_| 0),
                _ => Err(EINVAL),
            }),
            X_DUP2 => {
                if a[0] == a[1] {
                    r(self.vfs.fd(a[0] as i64).map(|_| a[1] as i64))
                } else {
                    self.dispatch(nr::DUP3, [a[0], a[1], 0, 0, 0, 0], out)
                }
            }
            X_POLL => {
                // poll(fds, n, ms) is ppoll with a timespec.
                let ms = a[2] as i32;
                self.ppoll_ns(a, (ms >= 0).then(|| ms as u64 * 1_000_000))
            }
            X_EPOLL_WAIT => {
                let ms = a[3] as i32;
                self.epoll_wait(a, (ms >= 0).then(|| ms as u64 * 1_000_000))
            }
            X_SELECT => {
                // select(n, r, w, x, timeval*) is pselect6 with a timespec.
                let ts = if a[4] == 0 {
                    None
                } else {
                    match self.read_bytes(a[4], 16) {
                        Ok(b) => {
                            let s = u64::from_le_bytes(b[0..8].try_into().unwrap());
                            let us = u64::from_le_bytes(b[8..16].try_into().unwrap());
                            Some(s.saturating_mul(1_000_000_000).saturating_add(us * 1000))
                        }
                        Err(e) => return Flow::Ret(-e),
                    }
                };
                self.pselect_ns(a, ts)
            }
            X_PAUSE => self.dispatch(nr::PPOLL, [0, 0, 0, 0, 0, 0], out),
            X_ALARM => {
                // alarm(s) is setitimer(ITIMER_REAL) with no interval.
                let v = [0u64, 0, a[0], 0].iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>();
                let old = [0u8; 32];
                let tmp = self.m.cpu.sp().saturating_sub(4096) & !15;
                let saved = self.read_bytes(tmp, 64).ok();
                let res = (|| {
                    self.write_bytes(tmp, &v)?;
                    self.write_bytes(tmp + 32, &old)?;
                    Ok::<_, i64>(())
                })();
                let flow = match res {
                    Ok(()) => self.dispatch(nr::SETITIMER, [0, tmp, tmp + 32, 0, 0, 0], out),
                    Err(e) => return Flow::Ret(-e),
                };
                let left = self.read_bytes(tmp + 48, 8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).unwrap_or(0);
                if let Some(s) = saved {
                    let _ = self.write_bytes(tmp, &s);
                }
                match flow {
                    Flow::Ret(e) if e < 0 => Flow::Ret(e),
                    Flow::Ret(_) => Flow::Ret(left as i64),
                    f => f,
                }
            }
            X_TIME => {
                let s = (self.clock_ns(0) / 1_000_000_000) as i64;
                if a[0] != 0 {
                    if let Err(e) = self.write_bytes(a[0], &s.to_le_bytes()) {
                        return Flow::Ret(-e);
                    }
                }
                Flow::Ret(s)
            }
            _ => {
                if self.trace || std::env::var_os("HF_UNIMPL").is_some() {
                    eprintln!("[hf] unimplemented x86-64 syscall {}", n - X_BASE);
                }
                Flow::Ret(-ENOSYS)
            }
        }
    }

    fn write_out(&mut self, fd: u64, data: &[u8], out: &mut dyn Write) -> i64 {
        if crate::hv::stats::on() {
            let kind = self.vfs.kind(fd as i64);
            let t0 = std::time::Instant::now();
            let r = self.write_out_(fd, data, out);
            crate::hv::stats::tag(kind, t0.elapsed().as_nanos() as u64);
            return r;
        }
        self.write_out_(fd, data, out)
    }

    fn write_out_(&mut self, fd: u64, data: &[u8], out: &mut dyn Write) -> i64 {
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
        if n >= crate::x86abi::X_BASE {
            return self.dispatch_x86(n, a, out);
        }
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
                self.waits.forget(self.threads[t].tid);
                self.traces.remove(&self.threads[t].tid);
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
            // libfuse takes requests through a pipe if it can: there are
            // none after the greeting, so this waits for the unmount.
            nr::SPLICE if self.vfs.fd(fd).is_ok_and(|f| matches!(f.node, crate::vfs::Node::Fuse(_))) => {
                let res = self.vfs.read(fd, &mut []).map_or_else(|e| -e, |n| n as i64);
                self.io_result(fd, res, 0, false)
            }
            // One message, spread over the buffers.
            nr::READV if self.vfs.netlink_of(fd).is_some() => match self.iovecs(a[1], a[2]) {
                Ok(iov) => match self.recv(fd, iov.iter().map(|v| v.1).sum(), 0) {
                    Ok((data, _)) => r(self.scatter(&iov, &data).map(|_| data.len() as i64)),
                    Err(e) => self.io_result(fd, -e, 0, false),
                },
                Err(e) => Flow::Ret(-e),
            },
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
                if let Some(Ok(ns)) = self.proc_link(&g).filter(|_| g.contains("/ns/")) {
                    // The descriptor stands for the namespace (see SETNS).
                    return self.vfs.open_bytes(&ns, b"", a[2]);
                }
                if let Some(o) = self.oom_file(&g, a[2] & 3 != 0) {
                    return self.vfs.open_shared(&g, o, a[2]);
                }
                if let Some(data) = self.proc_file(&g) {
                    return self.vfs.open_bytes(&g, &data, a[2]);
                }
                if let Some(names) = self.proc_dir(&g) {
                    return self.vfs.open_listing(&g, names, a[2]);
                }
                // A process's /proc file that isn't generated: there is none
                // (don't ask the host disk, which is slow to say so).
                if let Some((who, what)) = g.strip_prefix("/proc/").and_then(|r| r.split_once('/')) {
                    let me = who == "self" || who == "thread-self" || who.parse::<u64>().ok() == Some(self.pid);
                    if let (true, Some(n)) = (me, what.strip_prefix("fd/").and_then(|n| n.parse::<i64>().ok())) {
                        // Reopening one's own descriptor: a file by its path,
                        // anything else (pipe, socket) as a duplicate.
                        let (path, file) = {
                            let f = self.vfs.fd(n)?;
                            (f.path.clone(), matches!(f.node, crate::vfs::Node::File(_) | crate::vfs::Node::Image(..)))
                        };
                        return if file && path.starts_with('/') {
                            self.vfs.open(AT_FDCWD, &path, a[2])
                        } else {
                            self.vfs.dup(n, 0, None, a[2] & 0x80000 != 0)
                        };
                    }
                    if who == "self" || who == "thread-self" || who.parse::<u64>().is_ok() {
                        return Err(ENOENT);
                    }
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
                3 => self.vfs.fd(fd).map(|f| {
                    let fl = f.flags & !O_CLOEXEC;
                    if self.x64() { crate::x86abi::flags_out(fl) as i64 } else { fl as i64 }
                }), // F_GETFL
                1031 | 1032 => self.vfs.fd(fd).map(|_| crate::ipc::PIPE_CAP as i64), // F_SETPIPE_SZ, F_GETPIPE_SZ (fixed)
                1033 => self.vfs.seals(fd, Some(a[2] as u32)).map(|_| 0),       // F_ADD_SEALS
                1034 => self.vfs.seals(fd, None),                                 // F_GET_SEALS
                4 => self.vfs.set_status_flags(fd, a[2]).map(|_| 0),           // F_SETFL
                // Record locks (SQLite): advisory, always granted, as
                // `flock`. GETLK reports the range unlocked (F_UNLCK).
                5 | 36 => self.vfs.fd(fd).map(|_| ()).and_then(|()| self.write_bytes(a[2], &2i16.to_le_bytes())).map(|_| 0),
                6 | 7 | 37 | 38 => self.vfs.fd(fd).map(|_| 0),
                _ => Err(EINVAL),
            }),
            nr::IOCTL if self.vfs.is_binder(fd) => self.binder_ioctl(fd, a[1], a[2]),
            nr::IOCTL if self.vfs.snd(fd).is_some() => self.snd_ioctl(fd, a[1], a[2]).unwrap_or_else(|e| Flow::Ret(-e)),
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
                n if matches!(n & 0xff00, 0x4000 | 0x3e00) && self.vfs.is_sync(fd) => self.sync_ioctl(fd, n, a[2]),
                n @ 0x8910..=0x894f if self.vfs.inet_of(fd).is_some() || self.vfs.net_of(fd).is_some() || self.vfs.tcp_family(fd).is_some() => self.netif_ioctl(n, a[2]),
                n if n >> 8 & 0xff == 0x54 && self.vfs.tun(fd).is_some() => {
                    let t = self.vfs.tun(fd).unwrap();
                    self.tun_ioctl(&t, n, a[2])
                }
                // DMA_HEAP_IOCTL_ALLOC {len, fd, fd_flags, heap_flags}
                0xc018_4800 if self.vfs.is_heap(fd) => (|| {
                    let b = self.read_bytes(a[2], 24)?;
                    let word = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as u64;
                    let flags = if self.x64() { crate::x86abi::flags_in(word(12)) } else { word(12) };
                    let new = self.vfs.dma_buf(word(0) | word(4) << 32, flags)?;
                    self.write_bytes(a[2] + 8, &(new as i32).to_le_bytes()).map(|_| 0)
                })(),
                // DMA_BUF_IOCTL_SYNC and SET_NAME: there is one cache.
                n if n >> 8 & 0xff == 0x62 && self.vfs.is_dma_buf(fd) => match n & 0xff {
                    0 | 1 => Ok(0),
                    _ => Err(ENOTTY),
                },
                n if self.loop_dev(fd).is_some() => self.loop_ioctl(fd, n, a[2]),
                n if self.vfs.fd(fd).is_ok_and(|f| matches!(f.node, crate::vfs::Node::Mapper(_))) => self.mapper_ioctl(fd, n, a[2]),
                n if n >> 8 & 0xff == 0x45 && self.input_client(fd).is_some() => self.input_ioctl(fd, n, a[2]),
                n if self.vfs.fd(fd).is_ok_and(|f| crate::vfs::pty_of(&f.path).is_some()) => self.pty_ioctl(fd, n, a[2]),
                // The Bluetooth controller's serial line: TCGETS, TCSETS(W, F),
                // TCSBRK, TCXONC and TCFLSH. It is always raw.
                0x5401 if self.is_bt(fd) => self.write_bytes(a[2], &[0; 36]).map(|_| 0),
                0x5402..=0x5404 | 0x5409..=0x540b if self.is_bt(fd) => Ok(0),
                // Shared storage: vold gives each app's directory a quota
                // project and flags. There are no quotas, so they are
                // accepted and not kept. FS_IOC_FSGETXATTR, GETFLAGS:
                0x801c_581f if self.vfs.in_media(fd) => self.write_bytes(a[2], &[0; 28]).map(|_| 0),
                0x8008_6601 if self.vfs.in_media(fd) => self.write_bytes(a[2], &[0; 4]).map(|_| 0),
                0x401c_5820 | 0x4008_6602 if self.vfs.in_media(fd) => Ok(0),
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
                self.write_bytes(a[1], &self.stat_out(&st)).map(|_| 0)
            })()),
            nr::NEWFSTATAT => r((|| {
                let path = self.read_cstr(a[1])?;
                let st = self.stat_at(fd, &path, a[3])?;
                self.write_bytes(a[2], &self.stat_out(&st)).map(|_| 0)
            })()),
            nr::FACCESSAT | nr::FACCESSAT2 => r((|| {
                let path = self.read_cstr(a[1])?;
                let g = self.exe_path(self.vfs.resolve(fd, &path)?);
                let want = a[2] as u32 & 7; // R_OK 4, W_OK 2, X_OK 1
                if (extended_file(&g).is_some() && self.vfs.root.is_some()) || ((g.starts_with("/proc/") || g.starts_with(SELINUXFS)) && self.proc_file(&g).is_some()) {
                    return if want & 2 != 0 && extended_file(&g).is_some() { Err(EROFS) } else { Ok(0) }; // a generated file
                }
                let st = self.vfs.stat_path(&g)?;
                // The image's partitions are read-only filesystems: ART
                // refuses to load code from a file the app could write.
                if want & 2 != 0 && read_only_fs(&g) {
                    return Err(EROFS);
                }
                // Permission bits, for the real ids (or the effective ones
                // with AT_EACCESS), as Linux checks them.
                let eaccess = n == nr::FACCESSAT2 && a[3] & 0x200 != 0;
                let (uid, gid) = if eaccess { (self.cred.uid[1], self.cred.gid[1]) } else { (self.cred.uid[0], self.cred.gid[0]) };
                let bits = if self.vfs.shared(&g) {
                    // Shared storage: files are everyone's, none is a program.
                    if st.is_dir() { 7 } else { 6 }
                } else if uid == 0 {
                    // Root reads and writes anything; executes what anyone can.
                    if st.is_dir() || st.mode & 0o111 != 0 { 7 } else { 6 }
                } else if st.uid == uid {
                    st.mode >> 6 & 7
                } else if st.gid == gid || self.cred.groups.contains(&st.gid) {
                    st.mode >> 3 & 7
                } else {
                    st.mode & 7
                };
                if want & !bits != 0 {
                    return Err(EACCES);
                }
                Ok(0)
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
                match self.vfs.symlink(&target, &g) {
                    Err(EEXIST) if self.in_own_tmpfs(&g) => Ok(0),
                    r => r.map(|_| 0),
                }
            })()),
            nr::LINKAT => r((|| {
                const AT_SYMLINK_FOLLOW: u64 = 0x400;
                const AT_EMPTY_PATH: u64 = 0x1000;
                let from = match self.read_cstr(a[1])? {
                    p if p.is_empty() && a[4] & AT_EMPTY_PATH != 0 => self.vfs.fd(fd)?.path.clone(),
                    p => self.vfs.resolve(fd, &p)?,
                };
                let to = self.vfs.resolve(a[2] as i64, &self.read_cstr(a[3])?)?;
                self.vfs.link(&from, &to, a[4] & AT_SYMLINK_FOLLOW != 0).map(|_| 0)
            })()),
            nr::MKDIRAT => r((|| {
                let g = self.vfs.resolve(fd, &self.read_cstr(a[1])?)?;
                match self.vfs.mkdir(&g) {
                    Err(EEXIST) if self.in_own_tmpfs(&g) => {}
                    r => r?,
                }
                // The new directory's mode, and owner when not root (stat
                // reports 0755 and root otherwise).
                let perm = a[2] as u32 & 0o7777 & !self.cred.umask;
                let (uid, gid) = (self.cred.uid[1], self.cred.gid[1]);
                let owner = (uid != 0 || gid != 0).then_some((uid, gid));
                if owner.is_some() || perm != 0o755 {
                    self.vfs.set_meta(&g, owner, Some(perm))?;
                }
                Ok(0)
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
            nr::UMASK => Flow::Ret(std::mem::replace(&mut self.cred.umask, a[0] as u32 & 0o777) as i64),
            nr::GETUID => Flow::Ret(self.cred.uid[0] as i64),
            nr::GETEUID => Flow::Ret(self.cred.uid[1] as i64),
            nr::GETGID => Flow::Ret(self.cred.gid[0] as i64),
            nr::GETEGID => Flow::Ret(self.cred.gid[1] as i64),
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
                    self.waits.poked.push(self.pid);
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
                    let to_thread = self.threads[self.cur].pending & bit(sig) != 0;
                    if to_thread {
                        self.threads[self.cur].pending &= !bit(sig);
                    } else {
                        self.sigpend &= !bit(sig);
                    }
                    let timer = self.timer_sigs.remove(&(self.pid, if to_thread { self.threads[self.cur].tid } else { 0 }, sig));
                    if a[1] != 0 {
                        let mut info = [0u8; 128];
                        info[0..4].copy_from_slice(&(sig as u32).to_le_bytes());
                        // si_code: SI_TIMER (with si_timerid, si_overrun,
                        // si_value), SI_TKILL for a thread's, else SI_USER.
                        if let Some((id, value, overrun)) = timer {
                            info[8..12].copy_from_slice(&(-2i32).to_le_bytes());
                            info[12..16].copy_from_slice(&id.to_le_bytes());
                            info[16..20].copy_from_slice(&overrun.to_le_bytes());
                            info[24..32].copy_from_slice(&value.to_le_bytes());
                        } else if to_thread {
                            info[8..12].copy_from_slice(&(-6i32).to_le_bytes());
                        }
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
                15 if self.top.is_some() => { // PR_SET_NAME
                    let (tid, name) = (self.tid(), self.read_bytes(a[1], 16).unwrap_or_default());
                    self.top.as_mut().unwrap().name(tid, &name);
                    0
                }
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
                Flow::Ret(if self.m.mem.protect(addr, len, guest_prot(a[2])) { 0 } else { -ENOMEM })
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
            nr::TIMER_CREATE | nr::TIMER_SETTIME | nr::TIMER_GETTIME | nr::TIMER_GETOVERRUN | nr::TIMER_DELETE => r(self.posix_timer(n, a)),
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
                    self.waits.alarm = [self.waits.alarm, self.alarm.map(|a| a.0)].into_iter().flatten().min();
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
            nr::SCHED_GETSCHEDULER | nr::SCHED_SETSCHEDULER | nr::SCHED_SETPARAM | nr::SCHED_GETPARAM | nr::SETPRIORITY | nr::GETPRIORITY => r(self.priority(n, a)),
            nr::SCHED_GET_PRIORITY_MAX | nr::SCHED_GET_PRIORITY_MIN => Flow::Ret(if a[0] == 1 || a[0] == 2 { if n == nr::SCHED_GET_PRIORITY_MAX { 99 } else { 1 } } else { 0 }),
            // Owners and modes: kept by the Vfs (the host has neither) and
            // reported by stat; not enforced (the guest owns every file).
            // A socket's owner (netd gives it to the app a name is looked
            // up for): nothing here asks for it.
            nr::FCHMOD | nr::FCHOWN if self.vfs.net_of(fd).is_some() || self.vfs.inet_of(fd).is_some() || self.vfs.tcp_family(fd).is_some() => Flow::Ret(0),
            nr::FCHMOD | nr::FCHOWN | nr::FCHMODAT | nr::FCHMODAT2 | nr::FCHOWNAT => r((|| {
                let g = if matches!(n, nr::FCHMOD | nr::FCHOWN) {
                    self.vfs.fd(fd)?.path.clone()
                } else {
                    let path = self.read_cstr(a[1])?;
                    if path.is_empty() {
                        self.vfs.fd(fd)?.path.clone() // AT_EMPTY_PATH
                    } else {
                        self.vfs.resolve(fd, &path)?
                    }
                };
                self.vfs.lstat_path(&g)?;
                // Arguments after the fd (and, for *at, the path).
                let rest = if matches!(n, nr::FCHMOD | nr::FCHOWN) { &a[1..] } else { &a[2..] };
                match n {
                    nr::FCHOWN | nr::FCHOWNAT => self.vfs.set_meta(&g, Some((rest[0] as u32, rest[1] as u32)), None)?,
                    _ => self.vfs.set_meta(&g, None, Some(rest[0] as u32))?,
                }
                Ok(0)
            })()),
            nr::FDATASYNC | nr::SYNCFS => r(self.vfs.fd(fd).map(|_| 0)),
            nr::INOTIFY_INIT1 => r(self.vfs.inotify(a[0])),
            nr::INOTIFY_ADD_WATCH => r((|| {
                let g = self.vfs.resolve(AT_FDCWD, &self.read_cstr(a[1])?)?;
                self.vfs.watch(fd, &g, a[2] as u32)
            })()),
            nr::INOTIFY_RM_WATCH => r(self.vfs.unwatch(fd, a[1] as i32)),
            nr::SYNC_FILE_RANGE => r(self.vfs.fd(fd).map(|_| 0)),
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
            // Extended attributes: kept for the run, by path (see
            // `Vfs::xattrs`). SELinux labels are generated (`file_label`)
            // and setting them changes nothing.
            nr::SETXATTR..=nr::REMOVEXATTR_LAST => r((|| {
                const ENODATA: i64 = 61;
                const ERANGE: i64 = 34;
                // Each call comes as path, lpath and fd variants.
                let (op, variant) = ((n - nr::SETXATTR) / 3, (n - nr::SETXATTR) % 3);
                let path = if variant == 2 { self.vfs.fd(fd)?.path.clone() } else { self.vfs.resolve(AT_FDCWD, &self.read_cstr(a[0])?)? };
                let reply = |s: &mut Self, buf: u64, size: u64, v: &[u8]| -> Result<i64, i64> {
                    if size != 0 {
                        if (size as usize) < v.len() {
                            return Err(ERANGE);
                        }
                        s.write_bytes(buf, v)?;
                    }
                    Ok(v.len() as i64)
                };
                match op {
                    0 => {
                        // set(path, name, value, size, flags)
                        let name = self.read_cstr(a[1])?;
                        if name != "security.selinux" {
                            let v = self.read_bytes(a[2], a[3].min(65536))?;
                            self.vfs.xattrs.borrow_mut().entry(path).or_default().insert(name, v);
                        }
                        Ok(0)
                    }
                    1 => {
                        let name = self.read_cstr(a[1])?;
                        let v = if name == "security.selinux" {
                            // Directories are never `*_exec` (only programs are).
                            let dir = self.vfs.lstat_path(&path).is_ok_and(|s| s.is_dir());
                            let mut l = if dir && !path.starts_with("/sys/fs/bpf") { "u:object_r:system_file:s0".to_string() } else { file_label(&path) }.into_bytes();
                            l.push(0);
                            l
                        } else {
                            self.vfs.xattrs.borrow().get(&path).and_then(|m| m.get(&name)).cloned().ok_or(ENODATA)?
                        };
                        reply(self, a[2], a[3], &v)
                    }
                    2 => {
                        let mut names = b"security.selinux\0".to_vec();
                        if let Some(m) = self.vfs.xattrs.borrow().get(&path) {
                            for k in m.keys() {
                                names.extend(k.as_bytes());
                                names.push(0);
                            }
                        }
                        reply(self, a[1], a[2], &names)
                    }
                    _ => {
                        let name = self.read_cstr(a[1])?;
                        self.vfs.xattrs.borrow_mut().get_mut(&path).and_then(|m| m.remove(&name)).map(|_| 0).ok_or(ENODATA)
                    }
                }
            })()),
            // Filesystems are what the guest root holds: mounting (tmpfs
            // over /apex, cgroups, ...) is accepted and changes nothing.
            nr::MOUNT => {
                // Not modeled, except that a cgroup hierarchy's root gets
                // its control files.
                const MS_BIND: u64 = 0x1000;
                if a[3] & MS_BIND != 0 {
                    // Bind mounts of app data (vold's /data/data onto
                    // /data/user/0, init's /data_mirror) join two paths.
                    if let (Ok(src), Ok(target)) = (self.read_cstr(a[0]), self.read_cstr(a[1])) {
                        // Shared storage: /storage is a user's volumes. (Each
                        // app gets its own variant of it on a device; there is
                        // one view here, and only users' have all in them.)
                        let storage = if target == "/storage" { src.starts_with("/mnt/user/") } else { target.starts_with("/mnt/") && src.starts_with("/data/media") };
                        if target.starts_with("/data") || storage {
                            let _ = self.vfs.bind_mount(&src, &target);
                        }
                        // apexd: /apex/<name>@<version> also at /apex/<name>,
                        // where it is already.
                        let m = self.vfs.loop_mounts.borrow().iter().find(|m| m.1 == src).cloned();
                        if let Some((dev, _, fs)) = m {
                            self.vfs.loop_mounts.borrow_mut().push((dev, target, fs));
                        }
                    }
                } else if let (Ok(src), Ok(target)) = (self.read_cstr(a[0]), self.read_cstr(a[1])) {
                    let src = if src.starts_with("/dev/") { self.vfs.walk(&src, true).unwrap_or(src) } else { src };
                    if matches!(crate::loopdev::device(&src), Some(Some(_))) || crate::loopdev::mapped(&src).is_some() {
                        let fs = self.read_cstr(a[2]).unwrap_or_default();
                        return r(self.vfs.mount_loop(&src, &target, &fs).map(|_| 0));
                    }
                }
                if a[3] & MS_BIND == 0 && self.read_cstr(a[2]).is_ok_and(|t| t == "fuse") {
                    return r((|| {
                        let (target, options) = (self.read_cstr(a[1])?, self.read_cstr(a[4])?);
                        self.vfs.mount_fuse(&target, &options).map(|_| 0)
                    })());
                }
                if let Ok(target) = self.read_cstr(a[1]) {
                    self.vfs.cgroup_mounted(&target);
                    if self.read_cstr(a[2]).is_ok_and(|t| t == "binder") {
                        self.vfs.binderfs_mounted(&target);
                    }
                    if self.read_cstr(a[2]).is_ok_and(|t| t == "tmpfs") && target.starts_with("/data/") {
                        self.tmpfs_over.entry(self.pid).or_default().push(target.trim_end_matches('/').to_string());
                    }
                }
                Flow::Ret(0)
            }
            nr::UMOUNT2 => {
                if let Ok(target) = self.read_cstr(a[0]) {
                    self.vfs.umount_loop(&target);
                    self.vfs.umount_fuse(&target);
                }
                Flow::Ret(0)
            }
            nr::PIVOT_ROOT => Flow::Ret(0),
            // Namespaces share one view of the system, but a mount namespace
            // has an identity: Android's init tells by it whether it has left
            // the one it started in.
            // Loading a kernel module: every driver Android has here is built in.
            FINIT_MODULE => r(self.vfs.fd(fd).map(|_| 0)),
            nr::UNSHARE => {
                if a[0] & CLONE_NEWNS != 0 {
                    self.new_mnt_ns(self.pid);
                }
                Flow::Ret(0)
            }
            nr::SETNS => r(self.vfs.fd(a[0] as i32 as i64).map(|f| {
                if let Some(id) = f.path.strip_prefix("mnt:[").and_then(|s| s.strip_suffix(']')).and_then(|s| s.parse().ok()) {
                    self.mnt_ns.insert(self.pid, id);
                }
                0
            })),
            nr::WAITID => self.waitid(a),
            // User and group ids (kept, not enforced on files); limits and
            // priorities are accepted and not kept.
            nr::SETRESUID | nr::SETRESGID | nr::SETREUID | nr::SETREGID | nr::SETUID | nr::SETGID => {
                let root = self.cred.uid[1] == 0;
                let none = u32::MAX as u64;
                let uid = matches!(n, nr::SETRESUID | nr::SETREUID | nr::SETUID);
                let ids = if uid { &mut self.cred.uid } else { &mut self.cred.gid };
                let new = match n {
                    nr::SETRESUID | nr::SETRESGID => [a[0], a[1], a[2]],
                    // setreuid: a changed real id (or a new effective one
                    // other than the real) also sets the saved id.
                    nr::SETREUID | nr::SETREGID => {
                        let (r, e) = (a[0] & 0xffff_ffff, a[1] & 0xffff_ffff);
                        let saved = if r != none || (e != none && e as u32 != ids[0]) { if e != none { e } else { ids[1] as u64 } } else { none };
                        [r, e, saved]
                    }
                    // setuid: root sets all three; others the effective one.
                    _ if root => [a[0]; 3],
                    _ => [none, a[0], none],
                };
                r(Cred::set(ids, new, root))
            }
            nr::SETGROUPS => r((|| {
                if self.cred.uid[1] != 0 {
                    return Err(EPERM);
                }
                let n = a[0].min(65536);
                let b = self.read_bytes(a[1], n * 4)?;
                self.cred.groups = b.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
                Ok(0)
            })()),
            nr::GETGROUPS => r((|| {
                let g = self.cred.groups.clone();
                if a[0] == 0 {
                    return Ok(g.len() as i64);
                }
                if (a[0] as usize) < g.len() {
                    return Err(EINVAL);
                }
                let b: Vec<u8> = g.iter().flat_map(|v| v.to_le_bytes()).collect();
                self.write_bytes(a[1], &b).map(|_| g.len() as i64)
            })()),
            // setfsuid returns the previous fs id: the effective one.
            nr::SETFSUID => Flow::Ret(self.cred.uid[1] as i64),
            nr::SETFSGID => Flow::Ret(self.cred.gid[1] as i64),
            nr::SETRLIMIT | nr::IOPRIO_SET => Flow::Ret(0),
            nr::IOPRIO_GET => Flow::Ret(4),   // best effort, level 4
            nr::PERSONALITY => Flow::Ret(0),  // PER_LINUX
            nr::GETRESUID | nr::GETRESGID => r((|| {
                let ids = if n == nr::GETRESUID { self.cred.uid } else { self.cred.gid };
                for (p, v) in a[..3].iter().zip(ids) {
                    self.write_bytes(*p, &v.to_le_bytes())?;
                }
                Ok(0)
            })()),
            nr::BPF => r(self.bpf(a[0], a[1], a[2])),
            // Advisory locks always succeed: what they guard (iptables'
            // xtables.lock) has nothing to race on here.
            nr::FLOCK => r(self.vfs.fd(fd).map(|_| 0)),
            // One CPU runs every thread: a barrier across threads already
            // holds. QUERY reports the commands that are "supported".
            // (On several, stopping those that run is one.)
            nr::MEMBARRIER => Flow::Ret(match a[0] {
                0 => 1 | 8 | 16 | 32 | 64, // GLOBAL, PRIVATE_EXPEDITED (+REGISTER), SYNC_CORE (+REGISTER)
                16 | 64 => 0,
                _ => {
                    self.stop_all();
                    0
                }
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
                let g = if n == nr::STATFS {
                    let g = self.vfs.resolve(AT_FDCWD, &self.read_cstr(a[0])?)?;
                    if g != SELINUXFS {
                        self.vfs.stat_path(&g)?;
                    }
                    g
                } else {
                    self.vfs.fd(fd)?.path.clone()
                };
                // Which file system this is on: programs check that some
                // directories are what they should be.
                let under = |p: &str| g.strip_prefix(p).is_some_and(|r| r.is_empty() || r.starts_with('/'));
                let magic = [
                    (SELINUXFS, 0xf97c_ff8c),
                    ("/sys/fs/bpf", 0xcafe_4a11),
                    ("/sys/fs/cgroup", 0x6367_7270), // cgroup2
                    ("/sys/kernel/tracing", 0x7472_6163),
                    ("/sys", 0x6265_6572),
                    ("/proc", 0x9fa0),
                    ("/dev/pts", 0x1cd1),
                    ("/dev", 0x0102_1994), // tmpfs
                ]
                .iter()
                .find(|(p, _)| under(p))
                .map_or(0xef53, |m| m.1); // ext4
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
                2 | 10 if !self.vfs.may_internet(self.cred.uid[1]) => Err(EPERM),
                2 | 10 => self.vfs.inet(a[0], a[1]), // AF_INET, AF_INET6
                16 => self.vfs.netlink(a[1], a[2] as u32, self.pid as u32), // AF_NETLINK
                40 => self.vfs.inet(a[0], a[1]), // AF_VSOCK: see CONNECT
                // AF_KEY: IPsec keys. (Android's BPF code opens and closes one
                // just to wait for the kernel's readers.)
                15 if self.cred.uid[1] == 0 || self.cred.uid[1] == 1000 => self.vfs.inet(a[0], a[1]),
                15 => Err(EPERM),
                _ => Err(EAFNOSUPPORT),
            }),
            // AF_VSOCK to the host (CID 2): port 5000 is the emulator's pipe
            // service (`qemu_pipe_open_ns` sends every service but GL there:
            // sensors, ...). Nothing listens on other ports. A process that
            // keeps trying one (the radio daemon, for its modem, with no
            // pause) waits 100 ms per further attempt.
            nr::CONNECT if self.vfs.inet_of(fd).is_some_and(|(f, _)| f == 40) => {
                let addr = match self.read_bytes(a[1], 16) {
                    Ok(b) => b,
                    Err(e) => return Flow::Ret(-e),
                };
                let port = u32::from_le_bytes(addr[4..8].try_into().unwrap());
                let cid = u32::from_le_bytes(addr[8..12].try_into().unwrap());
                if cid == 2 && port == 5000 {
                    return r(self.vfs.vsock_to_pipe(fd).map(|_| 0));
                }
                let tries = self.vsock_tries.entry(self.pid).or_default();
                *tries += 1;
                if *tries > 1 && !std::mem::take(&mut self.threads[self.cur].timed_out) {
                    let deadline = self.clock.get() + 100_000_000;
                    return self.block(Block::Poll { waits: Vec::new(), deadline: Some(deadline) });
                }
                Flow::Ret(-104) // ECONNRESET
            }
            nr::SOCKETPAIR => r((|| {
                if a[0] != 1 {
                    return Err(EAFNOSUPPORT);
                }
                let (x, y) = self.vfs.socketpair(a[1], self.ucred())?;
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
            nr::BIND | nr::LISTEN | nr::CONNECT | nr::ACCEPT | nr::ACCEPT4 | nr::GETSOCKNAME | nr::GETPEERNAME | nr::SENDTO | nr::SENDMSG | nr::RECVFROM | nr::RECVMSG | nr::SHUTDOWN | nr::SETSOCKOPT | nr::GETSOCKOPT
                if self.vfs.net_of(fd).is_some() =>
            {
                self.net_call(n, fd, a)
            }
            // TCP to another machine.
            nr::CONNECT if self.vfs.tcp_family(fd).is_some() && self.read_inet_addr(a[1], a[2]).is_ok_and(|a| !a.0) => match self.vfs.tcp_out(fd) {
                Ok(()) => self.net_call(n, fd, a),
                Err(e) => Flow::Ret(-e),
            },
            // Their address is given; a sockaddr_nl also has groups.
            nr::BIND if self.vfs.netlink_of(fd).is_some() => r(self.read_bytes(a[1], 12).and_then(|b| {
                let groups = u32::from_le_bytes(b[8..].try_into().unwrap());
                self.vfs.netlink_groups(fd, groups as u64, 0).map(|_| 0)
            })),
            nr::CONNECT if self.vfs.netlink_of(fd).is_some() => Flow::Ret(0),
            // SOL_NETLINK: NETLINK_ADD_MEMBERSHIP, NETLINK_DROP_MEMBERSHIP
            nr::SETSOCKOPT if self.vfs.netlink_of(fd).is_some() && a[1] == 270 && matches!(a[2], 1 | 2) => r(self.read_u32(a[3]).and_then(|g| {
                let bit = if (1..=64).contains(&g) { 1 << (g - 1) } else { 0 };
                self.vfs.netlink_groups(fd, if a[2] == 1 { bit } else { 0 }, if a[2] == 2 { bit } else { 0 }).map(|_| 0)
            })),
            nr::BIND => r((|| {
                let name = if self.vfs.tcp_family(fd).is_some() {
                    let (local, port) = self.read_inet_addr(a[1], a[2])?;
                    if !local {
                        return Err(EADDRNOTAVAIL);
                    }
                    format!("tcp:{}", if port == 0 { self.vfs.free_port()? } else { port })
                } else {
                    self.read_sockaddr(a[1], a[2])?
                };
                self.vfs.bind(fd, &name)?;
                if self.passcred_unbound.remove(&(self.pid, fd)) {
                    self.passcred.insert(name);
                }
                Ok(0)
            })()),
            nr::LISTEN => r((|| {
                if self.vfs.tcp_family(fd).is_some() {
                    self.vfs.tcp_autobind(fd)?;
                }
                let (reg, me) = (self.vfs.sockets.clone(), self.ucred());
                self.vfs.sock_change(fd, |s| s.listen(&reg, me)).map(|_| 0)
            })()),
            nr::CONNECT => r((|| {
                let name = if self.vfs.tcp_family(fd).is_some() {
                    let (local, port) = self.read_inet_addr(a[1], a[2])?;
                    if !local {
                        return Err(ENETUNREACH); // (went out above)
                    }
                    self.vfs.tcp_autobind(fd)?;
                    format!("tcp:{port}")
                } else {
                    self.read_sockaddr(a[1], a[2])?
                };
                let (reg, me) = (self.vfs.sockets.clone(), self.ucred());
                self.vfs.sock_change(fd, |s| s.connect(&reg, &name, me)).map(|_| 0)
            })()),
            nr::ACCEPT | nr::ACCEPT4 => match self.vfs.accept(fd, if n == nr::ACCEPT4 { a[3] } else { 0 }) {
                Ok((new, peer)) => r(self.write_sock_name(fd, a[1], a[2], peer.as_deref()).map(|_| new)),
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
                self.write_sock_name(fd, a[1], a[2], name.as_deref()).map(|_| 0)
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
                let full = self.netlink_size(fd, a[3]);
                let flow = self.recv(fd, a[2], a[3]);
                match flow {
                    Ok((data, _)) => {
                        let res = self.write_bytes(a[1], &data).and_then(|_| {
                            if a[4] != 0 {
                                let peer = self.peer_name(fd);
                                self.write_sock_name(fd, a[4], a[5], peer.as_deref())?;
                            }
                            Ok(full.unwrap_or(data.len()) as i64)
                        });
                        r(res)
                    }
                    Err(e) => self.io_result(fd, -e, 0, false),
                }
            }
            nr::RECVMSG => match self.read_msghdr(a[1]) {
                Ok((iov, ctl)) => {
                    let total: u64 = iov.iter().map(|v| v.1).sum();
                    let netlink = self.vfs.netlink_of(fd).is_some();
                    let full = self.netlink_size(fd, a[2]);
                    let cut = netlink && self.vfs.pending(fd).is_ok_and(|n| n as u64 > total);
                    match self.recv(fd, total, a[2]) {
                        Ok((data, fds)) => r(self.scatter(&iov, &data).and_then(|_| {
                            let had_fds = !fds.is_empty();
                            let (mut ctl_len, ctrunc) = self.put_rights(a[1], ctl.len(), fds, a[2] & 0x4000_0000 != 0)?; // MSG_CMSG_CLOEXEC
                            // SCM_CREDENTIALS for a reader with room for them
                            // (lmkd drops messages without). The sender isn't
                            // tracked: report the system user.
                            let passcred = self.vfs.sock(fd).ok().and_then(|s| s.name()).is_some_and(|n| self.passcred.contains(&n));
                            if !had_fds && ctl.len() >= 32 && passcred {
                                let mut c = 28u64.to_le_bytes().to_vec(); // CMSG_LEN(12)
                                c.extend(1u32.to_le_bytes()); // SOL_SOCKET
                                c.extend(2u32.to_le_bytes()); // SCM_CREDENTIALS
                                c.extend(0u32.to_le_bytes()); // pid
                                let id = if netlink { 0u32 } else { 1000 }; // (netlink's is the kernel)
                                c.extend(id.to_le_bytes()); // uid
                                c.extend(id.to_le_bytes()); // gid
                                c.extend([0; 4]);
                                let at = u64::from_le_bytes(self.read_bytes(a[1] + 32, 8)?.try_into().unwrap());
                                self.write_bytes(at, &c)?;
                                ctl_len = 32;
                            }
                            // No name (connected sockets).
                            let name = u64::from_le_bytes(self.read_bytes(a[1], 8)?.try_into().unwrap());
                            if netlink && name != 0 {
                                self.write_sock_name(fd, name, a[1] + 8, None)?;
                            } else {
                                self.write_bytes(a[1] + 8, &0u32.to_le_bytes())?;
                            }
                            self.write_bytes(a[1] + 40, &(ctl_len as u64).to_le_bytes())?;
                            self.write_bytes(a[1] + 48, &(if ctrunc { 8u32 } else { 0 } | if cut { 0x20 } else { 0 }).to_le_bytes())?; // MSG_CTRUNC, MSG_TRUNC
                            Ok(full.unwrap_or(data.len()) as i64)
                        })),
                        Err(e) => self.io_result(fd, -e, 0, false),
                    }
                }
                Err(e) => Flow::Ret(-e),
            },
            nr::SHUTDOWN => r(self.vfs.sock_change(fd, |s| s.shutdown(a[1])).map(|_| 0)),
            nr::SETSOCKOPT => r((|| {
                let name = self.vfs.sock(fd)?.name();
                if (a[1], a[2]) == (1, 16) {
                    // SO_PASSCRED
                    let on = a[4] >= 4 && self.read_u32(a[3])? != 0;
                    match (name, on) {
                        (Some(n), true) => _ = self.passcred.insert(n),
                        (Some(n), false) => _ = self.passcred.remove(&n),
                        (None, true) => _ = self.passcred_unbound.insert((self.pid, fd)),
                        (None, false) => _ = self.passcred_unbound.remove(&(self.pid, fd)),
                    }
                }
                Ok(0)
            })()),
            nr::GETSOCKOPT => r(self.getsockopt(fd, a)),
            nr::PSELECT6 => self.pselect6(a),
            nr::EXECVE => self.execve(AT_FDCWD, a),
            nr::EXECVEAT => self.execve(fd, [a[1], a[2], a[3], a[4], 0, 0]),
            // rt_sigqueueinfo(pid, sig, info): a signal to a process, with
            // data (debuggerd asks for a backtrace this way).
            nr::RT_SIGQUEUEINFO => self.signal(a[0], None, a[1] as usize),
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
                // tgkill names the thread group too: a tid of another process
                // is "no such thread" (a forked child must not reach its parent).
                let owner = owner.filter(|&pid| n == nr::TKILL || pid == a[0]);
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
                        7 => crate::vfs::MAX_FDS as u64, // RLIMIT_NOFILE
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
                let machine = if self.x64() { "x86_64" } else { "aarch64" };
                let release = self.vfs.kernel().release.clone();
                for (i, f) in ["Linux", "hyperfluid", &release, "#1 SMP", machine, ""].iter().enumerate() {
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
                let made = if a[0] & CLONE_VM == 0 || a[0] & CLONE_VFORK != 0 { self.fork(a) } else { self.clone_thread(a) };
                self.traced_clone(a[0], made)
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
            nr::RSEQ => Flow::Ret(-ENOSYS),
            nr::PTRACE => r(self.ptrace(a)),
            _ => self.more(n, a, out),
        }
    }

    fn mmap(&mut self, a: [u64; 6]) -> Result<i64, i64> {
        const MAP_FIXED: u64 = 0x10;
        const MAP_ANONYMOUS: u64 = 0x20;
        let (addr, len, flags, fd, off) = (a[0] & crate::memory::TAG_MASK, page_up(a[1]), a[3], a[4] as i64, a[5]);
        let prot = guest_prot(a[2]);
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
        } else if flags & 0x40 != 0 && self.x64() {
            // MAP_32BIT (x86-64): the second gigabyte, as on Linux. ART puts
            // its heap there, for 32-bit object references.
            let at = self.m.mem.find_free(0x4000_0000, 0x8000_0000, len).ok_or(ENOMEM)?;
            self.take_fixed(at, len);
            at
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
            if a[2] & 2 != 0 && matches!(self.vfs.fd(fd)?.node, crate::vfs::Node::Image(..)) {
                return Err(EACCES); // PROT_WRITE on a file open for reading
            }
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
            if !matches!(f.node, crate::vfs::Node::File(_) | crate::vfs::Node::Image(..)) {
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
        use crate::bpf::{Btf, Kind, Map, Obj, Prog};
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
        const PROG_GET_NEXT_ID: u64 = 11;
        const MAP_GET_NEXT_ID: u64 = 12;
        const PROG_GET_FD_BY_ID: u64 = 13;
        const MAP_GET_FD_BY_ID: u64 = 14;
        const OBJ_GET_INFO_BY_FD: u64 = 15;
        const BTF_LOAD: u64 = 18;
        const BTF_GET_FD_BY_ID: u64 = 19;
        const MAP_LOOKUP_AND_DELETE_ELEM: u64 = 21;
        const BTF_GET_NEXT_ID: u64 = 23;
        const ITER_CREATE: u64 = 33;
        const PROG_BIND_MAP: u64 = 35;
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
                self.vfs.bpf_fd(Obj::Map(std::rc::Rc::new(std::cell::RefCell::new(m))).listed(), BPF_F_CLOEXEC_ALWAYS)
            }
            PROG_GET_NEXT_ID | MAP_GET_NEXT_ID | BTF_GET_NEXT_ID => {
                let kind = match cmd {
                    PROG_GET_NEXT_ID => Kind::Prog,
                    MAP_GET_NEXT_ID => Kind::Map,
                    _ => Kind::Btf,
                };
                let next = crate::bpf::next_id_of(kind, u32_at(0))?;
                self.write_bytes(attr + 4, &next.to_le_bytes()).map(|_| 0)
            }
            PROG_GET_FD_BY_ID | MAP_GET_FD_BY_ID | BTF_GET_FD_BY_ID => {
                let kind = match cmd {
                    PROG_GET_FD_BY_ID => Kind::Prog,
                    MAP_GET_FD_BY_ID => Kind::Map,
                    _ => Kind::Btf,
                };
                self.vfs.bpf_fd(Obj::by_id(kind, u32_at(0))?, BPF_F_CLOEXEC_ALWAYS)
            }
            BTF_LOAD => {
                let size = u32_at(16) as u64;
                if size > 16 << 20 {
                    return Err(E2BIG);
                }
                let b = Btf::new(self.read_bytes(u64_at(0), size)?)?;
                self.vfs.bpf_fd(Obj::Btf(std::rc::Rc::new(b)).listed(), BPF_F_CLOEXEC_ALWAYS)
            }
            // An iterator's output, which its program would write: none.
            ITER_CREATE => match self.vfs.bpf_obj(u32_at(0) as i32 as i64)? {
                Obj::Link(_) => self.vfs.open_bytes("anon_inode:bpf_iter", b"", O_CLOEXEC),
                _ => Err(EINVAL),
            },
            PROG_BIND_MAP => Ok(0),
            MAP_LOOKUP_ELEM | MAP_UPDATE_ELEM | MAP_DELETE_ELEM | MAP_GET_NEXT_KEY | MAP_LOOKUP_AND_DELETE_ELEM => {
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
                    MAP_LOOKUP_AND_DELETE_ELEM => {
                        let k = key(self)?;
                        let v = m.borrow().lookup(&k)?;
                        m.borrow_mut().delete(&k)?;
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
                self.vfs.bpf_fd(Obj::Prog(std::rc::Rc::new(p)).listed(), BPF_F_CLOEXEC_ALWAYS)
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
                    Obj::Btf(b) => {
                        // Its data goes where the caller's struct points.
                        let ask = self.read_bytes(u64_at(8), 12)?;
                        let (to, room) = (u64::from_le_bytes(ask[..8].try_into().unwrap()), u32::from_le_bytes(ask[8..].try_into().unwrap()));
                        self.write_bytes(to, &b.data[..b.data.len().min(if to == 0 { 0 } else { room as usize })])?;
                        let mut info = b.info();
                        info[..8].copy_from_slice(&to.to_le_bytes());
                        info
                    }
                };
                let n = (u32_at(4) as usize).min(info.len());
                self.write_bytes(u64_at(8), &info[..n])?;
                self.write_bytes(attr + 4, &(n as u32).to_le_bytes())?;
                Ok(0)
            }
            PROG_ATTACH | PROG_DETACH => {
                // target_fd, attach_bpf_fd, attach_type, attach_flags
                let target = self.vfs.fd(u32_at(0) as i32 as i64)?.path.clone();
                let prog = match self.vfs.bpf_obj(u32_at(4) as i32 as i64) {
                    Ok(Obj::Prog(p)) => Some(p),
                    _ if cmd == PROG_DETACH => None,
                    Ok(_) => return Err(EINVAL),
                    Err(e) => return Err(e),
                };
                match prog {
                    Some(p) if cmd == PROG_ATTACH => crate::bpf::attach(&target, u32_at(8), p, u32_at(12))?,
                    p => crate::bpf::detach(&target, u32_at(8), p.map(|p| p.id))?,
                }
                Ok(0)
            }
            PROG_QUERY => {
                // target_fd, attach_type, query_flags, attach_flags,
                // prog_ids, prog_cnt (in: room, out: how many)
                let target = self.vfs.fd(u32_at(0) as i32 as i64)?.path.clone();
                let ids = crate::bpf::attached(&target, u32_at(4));
                let room = u32_at(24) as usize;
                self.write_bytes(attr + 24, &(ids.len() as u32).to_le_bytes())?;
                if u64_at(16) != 0 {
                    let b: Vec<u8> = ids.iter().take(room).flat_map(|i| i.to_le_bytes()).collect();
                    self.write_bytes(u64_at(16), &b)?;
                    if ids.len() > room {
                        return Err(ENOSPC);
                    }
                }
                Ok(0)
            }
            RAW_TRACEPOINT_OPEN | LINK_CREATE => {
                let fd = if cmd == LINK_CREATE { u32_at(0) } else { u32_at(8) };
                match self.vfs.bpf_obj(fd as i32 as i64)? {
                    Obj::Prog(p) => self.vfs.bpf_fd(Obj::Link(p), BPF_F_CLOEXEC_ALWAYS),
                    _ => Err(EINVAL),
                }
            }
            // (LINK_CREATE also takes a map to attach: struct_ops, not had.)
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
        ctx.set_pid(me, self.pid, self.cred.uid[1]);
        let r = |res: Result<(), i64>| Flow::Ret(res.map_or_else(|e| -e, |_| 0));
        match cmd {
            BINDER_WRITE_READ => {
                // (Its calls carry its priority to those who answer them.)
                let low = self.waits.prio(tid).background(self.in_background(self.pid));
                crate::waits::set_front(!low || crate::waits::lifted(self.pid, tid));
                self.binder_write_read(&ctx, me, tid, fd, arg)
            }
            BINDER_VERSION => r(self.write_bytes(arg, &PROTOCOL_VERSION.to_le_bytes())),
            BINDER_SET_MAX_THREADS => r(self.read_u32(arg).map(|n| ctx.set_max_threads(me, n))),
            BINDER_ENABLE_ONEWAY_SPAM_DETECTION => r(self.read_u32(arg).map(|n| ctx.set_spam_detection(me, n != 0))),
            BINDER_GET_EXTENDED_ERROR => {
                let (id, cmd, why) = ctx.take_error(me, tid);
                let b: Vec<u8> = [id, cmd, why as u32].iter().flat_map(|v| v.to_le_bytes()).collect();
                r(self.write_bytes(arg, &b))
            }
            BINDER_FREEZE => self.binder_freeze(arg),
            BINDER_GET_FROZEN_INFO => r((|| {
                let pid = self.read_u32(arg)? as u64;
                let infos: Vec<(u32, u32)> = self.binder_devices().iter().filter_map(|c| c.frozen_info(pid)).collect();
                let (sync, asy) = infos.into_iter().reduce(|a, b| (a.0 | b.0, a.1 | b.1)).ok_or(EINVAL)?;
                self.write_bytes(arg + 4, &sync.to_le_bytes())?;
                self.write_bytes(arg + 8, &asy.to_le_bytes())
            })()),
            BINDER_GET_NODE_DEBUG_INFO => r((|| {
                let after = u64::from_le_bytes(self.read_bytes(arg, 8)?.try_into().unwrap());
                let (ptr, cookie, strong, weak) = ctx.next_node(me, after).unwrap_or_default();
                let mut b = ptr.to_le_bytes().to_vec();
                b.extend(cookie.to_le_bytes());
                b.extend((strong as u32).to_le_bytes());
                b.extend((weak as u32).to_le_bytes());
                self.write_bytes(arg, &b)
            })()),
            BINDER_GET_NODE_INFO_FOR_REF => r((|| {
                let b = self.read_bytes(arg, 24)?;
                if b[4..].iter().any(|&b| b != 0) {
                    return Err(EINVAL);
                }
                let n = ctx.strong_count(me, u32::from_le_bytes(b[..4].try_into().unwrap()))?;
                self.write_bytes(arg + 4, &n.to_le_bytes())
            })()),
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

    /// Every binder device in use (a process is frozen on all of them).
    fn binder_devices(&self) -> Vec<std::rc::Rc<crate::binder::Ctx>> {
        self.vfs.binder.borrow().values().cloned().collect()
    }

    /// `BINDER_FREEZE` {pid, enable, timeout_ms}: ActivityManager does it
    /// before it stops a cached app, and to let it go on. A process with
    /// calls still to finish gets `timeout_ms` for them.
    fn binder_freeze(&mut self, arg: u64) -> Flow {
        let (pid, enable, ms) = match self.read_bytes(arg, 12) {
            Ok(b) => {
                let w = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as u64;
                (w(0), w(4) != 0, w(8))
            }
            Err(e) => return Flow::Ret(-e),
        };
        let devs = self.binder_devices();
        let waited = std::mem::take(&mut self.threads[self.cur].timed_out);
        let mut any = false;
        for d in &devs {
            any |= match (enable, waited) {
                (false, _) => d.frozen(pid, false),
                (true, false) => d.freeze(pid),
                (true, true) => true,
            };
        }
        if !any {
            return Flow::Ret(-EINVAL);
        }
        if enable && devs.iter().any(|d| d.busy(pid)) {
            if ms > 0 && !waited {
                let deadline = self.clock.get() + ms * 1_000_000;
                return self.block(Block::Poll { waits: Vec::new(), deadline: Some(deadline) });
            }
            devs.iter().for_each(|d| d.freeze_failed(pid));
            return Flow::Ret(-EAGAIN);
        }
        if enable {
            devs.iter().for_each(|d| _ = d.frozen(pid, true));
        }
        Flow::Ret(0)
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
            ctx.set_waiting(me, tid, false);
            let mut proc_ok = true;
            while let Some(item) = ctx.read_in(me, tid, (r_size - r_done) as usize - out.len(), &mut proc_ok) {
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
                ctx.set_waiting(me, tid, true);
                let wait = Wait { ready: crate::ipc::Ready::Binder(ctx.clone(), me, Some(tid)), events: crate::vfs::POLLIN };
                return Ok(Some(self.block(Block::Io(wait))));
            }
            if r_done == 0 && ctx.spawn_looper(me, tid) {
                out[..4].copy_from_slice(&crate::binder::br::SPAWN_LOOPER.to_le_bytes()); // (in place of the no-op)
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
    /// Generated /proc directories, as (name, d_type): `/proc` itself (the
    /// live pids), `/proc/<pid>`, its `task` (thread ids) and
    /// `task/<tid>`, for any live process; `fd` (open files) of this one.
    fn proc_dir(&self, g: &str) -> Option<Vec<(String, u8)>> {
        const FILES: [&str; 7] = ["stat", "status", "cmdline", "comm", "oom_score_adj", "cgroup", "maps"];
        let files = || FILES.iter().map(|f| (f.to_string(), 8u8));
        if g == "/proc" {
            let mut pids: Vec<u64> = self.procs.iter().filter(|p| p.ended.is_none()).map(|p| p.pid).collect();
            if self.ended.is_none() {
                pids.push(self.pid);
            }
            pids.sort();
            let mut v: Vec<(String, u8)> = vec![("self".into(), 10), ("thread-self".into(), 10)];
            v.extend(["meminfo", "stat", "cpuinfo", "mounts", "cgroups"].iter().map(|f| (f.to_string(), 8)));
            v.extend(pids.into_iter().map(|p| (p.to_string(), 4)));
            return Some(v);
        }
        let rest = g.strip_prefix("/proc/")?;
        let (who, what) = rest.split_once('/').unwrap_or((rest, ""));
        let k = self.proc_who(who, true)?;
        let threads = match k {
            None => &self.threads,
            Some(k) => &self.procs[k].threads,
        };
        let live = || threads.iter().filter(|t| !matches!(t.state, TState::Dead));
        match what {
            "" => {
                let mut v: Vec<(String, u8)> = files().chain([("task".to_string(), 4u8), ("attr".into(), 4), ("ns".into(), 4), ("exe".into(), 10)]).collect();
                if k.is_none() {
                    v.push(("fd".into(), 4));
                }
                Some(v)
            }
            "task" => Some(live().map(|t| (t.tid.to_string(), 4)).collect()),
            "fd" if k.is_none() => Some(self.vfs.open_fds().into_iter().map(|k| (k.to_string(), 10)).collect()),
            t => {
                let tid: u64 = t.strip_prefix("task/")?.parse().ok()?;
                live().any(|t| t.tid == tid).then(|| files().filter(|(f, _)| matches!(f.as_str(), "stat" | "status" | "comm")).collect())
            }
        }
    }

    /// Whose `/proc/<who>` this is: `Some(None)` for this process,
    /// `Some(Some(k))` for parked process `k`, None for no process. A
    /// thread id counts as its process only with `tids`.
    fn proc_who(&self, who: &str, tids: bool) -> Option<Option<usize>> {
        if who == "self" || who == "thread-self" {
            return Some(None);
        }
        let id: u64 = who.parse().ok()?;
        if id == self.pid || (tids && self.threads.iter().any(|t| t.tid == id && !matches!(t.state, TState::Dead))) {
            return Some(None);
        }
        let k = self.procs.iter().position(|p| p.pid == id || (tids && p.threads.iter().any(|t| t.tid == id && !matches!(t.state, TState::Dead))))?;
        Some(Some(k))
    }

    /// `/proc/<pid>/task/<tid>/<file>` as `/proc/<tid>/<file>` (thread
    /// files are the process's), when `tid` is one of `pid`'s threads.
    fn proc_task_path(&self, g: &str) -> Option<String> {
        let rest = g.strip_prefix("/proc/")?;
        let (who, rest) = rest.split_once("/task/")?;
        let (tid, file) = rest.split_once('/')?;
        let k = self.proc_who(who, false)?;
        let threads = match k {
            None => &self.threads,
            Some(k) => &self.procs[k].threads,
        };
        let id: u64 = tid.parse().ok()?;
        threads.iter().any(|t| t.tid == id && !matches!(t.state, TState::Dead)).then(|| format!("/proc/{tid}/{file}"))
    }

    /// The kept `oom_score_adj` of the process `/proc/<who>/oom_score_adj`
    /// names: emptied for a writer (the value it writes replaces the old),
    /// tidied to one value for a reader.
    fn oom_file(&mut self, g: &str, write: bool) -> Option<crate::memory::ShmRef> {
        let g = self.proc_task_path(g).unwrap_or_else(|| g.to_string());
        let who = g.strip_prefix("/proc/")?.strip_suffix("/oom_score_adj")?;
        let pid = match self.proc_who(who, true)? {
            None => self.pid,
            Some(k) => self.procs[k].pid,
        };
        let s = self.oom_adj.entry(pid).or_insert_with(|| crate::memory::Shm::new(0, "oom_score_adj")).clone();
        {
            let mut o = s.borrow_mut();
            let mut b = vec![0; o.len().min(64)];
            let n = o.read_at(0, &mut b);
            let text = String::from_utf8_lossy(&b[..n]);
            let v: i32 = text.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0);
            let v = format!("{}\n", v.clamp(-1000, 1000));
            o.set_len(0);
            if !write {
                o.write_at(0, v.as_bytes());
                o.set_len(v.len());
            }
        }
        Some(s)
    }

    /// Memory mappings in `/proc/<pid>/maps` form.
    fn maps_text(mem: &crate::memory::Memory) -> Vec<u8> {
        let mut s = String::new();
        for m in mem.maps() {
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
        s.into_bytes()
    }

    /// The image's Android API level.
    fn sdk(&self) -> Option<u32> {
        sdk_level(&String::from_utf8_lossy(&self.vfs.read_file("/system/build.prop").ok()?))
    }

    fn proc_file(&self, g: &str) -> Option<Vec<u8>> {
        if g == "/vendor/etc/fstab.ranchu" && self.sdk().is_some_and(|v| v > 34) {
            // The board's partitions: here they are directories, in place
            // already (see INIT_RC_EXTRA for what mounting /data would do).
            return Some(b"# HyperFluid: everything is mounted.\n".to_vec());
        }
        // (/proc/net is the asking process's own.)
        match g.strip_prefix("/proc/").and_then(|p| p.strip_prefix("net/").or_else(|| p.split_once("/net/").map(|p| p.1))) {
            // How long a scheduler's tick is: in packet scheduling, 64 ns.
            Some("psched") => return Some(b"000003e8 00000040 000f4240 3b9aca00\n".to_vec()),
            // IPv6's only address is loopback's.
            Some("if_inet6") => return Some(b"00000000000000000000000000000001 01 80 10 80       lo\n".to_vec()),
            _ => {}
        }
        if g == "/proc/filesystems" {
            let nodev = ["sysfs", "tmpfs", "bdev", "proc", "cgroup", "cgroup2", "devtmpfs", "binder", "configfs", "debugfs", "tracefs", "securityfs", "selinuxfs", "bpf", "pipefs", "ramfs", "devpts", "overlay", "functionfs", "incremental-fs", "fuse", "fusectl"];
            let mut s: String = nodev.iter().map(|f| format!("nodev\t{f}\n")).collect();
            s += "\text4\n\text3\n\text2\n\tvfat\n\texfat\n\tf2fs\n\terofs\n";
            return Some(s.into_bytes());
        }
        if g == "/proc/cmdline" {
            return Some(b"console=ttyS0 bootconfig\n".to_vec());
        }
        if g == "/proc/bootconfig" {
            // What a boot loader tells Android. (Android 14 has always run
            // here without its board's init script; later ones need it.)
            let new = self.sdk().is_some_and(|v| v > 34);
            return Some(if new { BOOTCONFIG.into() } else { Vec::new() });
        }
        if let Some(extra) = extended_file(g).filter(|_| self.vfs.root.is_some()) {
            // The image's own file (if any), then HyperFluid's lines.
            let mut b = self.vfs.read_file(g).unwrap_or_default();
            if !b.is_empty() && !b.ends_with(b"\n") {
                b.push(b'\n');
            }
            b.extend_from_slice(extra.as_bytes());
            if g == ODM_BUILD_PROP {
                if self.sdk().is_none_or(|v| v <= 34) {
                    b.extend_from_slice(ODM_PROPS_FLAT_APEX.as_bytes());
                } else {
                    b.extend_from_slice(ODM_PROPS_GC.as_bytes());
                }
                let image = self.vfs.read_file(PRODUCT_BUILD_PROP).unwrap_or_default();
                let image = String::from_utf8_lossy(&image);
                let fingerprint = image.lines().find_map(|l| l.strip_prefix("ro.product.build.fingerprint="));
                b.extend_from_slice(crate::device::current().props(fingerprint).as_bytes());
            }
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
        if g == "/proc/meminfo" {
            // The RAM the guest is told about, mostly free (as `sysinfo`).
            let total = self.ram / 1024;
            let used = (self.m.mem.resident_pages() as u64 * PAGE / 1024).min(total / 2);
            let free = total - used;
            let rows = [
                ("MemTotal", total),
                ("MemFree", free),
                ("MemAvailable", free),
                ("Buffers", 0),
                ("Cached", 0),
                ("SwapCached", 0),
                ("Active", used / 2),
                ("Inactive", used / 2),
                ("SwapTotal", 0),
                ("SwapFree", 0),
                ("Dirty", 0),
                ("AnonPages", used),
                ("Mapped", 0),
                ("Shmem", 0),
                ("KReclaimable", 0),
                ("Slab", 0),
                ("SReclaimable", 0),
                ("SUnreclaim", 0),
                ("KernelStack", 0),
                ("PageTables", 0),
                ("CommitLimit", total),
                ("Committed_AS", used),
                ("VmallocTotal", 34359738367),
                ("VmallocUsed", 0),
            ];
            return Some(rows.iter().map(|(k, v)| format!("{:<16}{v:>8} kB\n", format!("{k}:"))).collect::<String>().into_bytes());
        }
        if g == "/proc/stat" {
            // The guest's clock stands still while it idles: all user time.
            let t = format!("{} 0 0 0 0 0 0 0 0 0", self.clock.get() / 10_000_000);
            let (boot, n) = (self.wall_base / 1_000_000_000, self.procs.len() + 1);
            return Some(format!("cpu  {t}\ncpu0 {t}\nintr 0\nctxt 0\nbtime {boot}\nprocesses {n}\nprocs_running 1\nprocs_blocked 0\nsoftirq 0\n").into_bytes());
        }
        if g == "/proc/cpuinfo" {
            let cpus = 1;
            let mut s = String::new();
            for i in 0..cpus {
                if self.x64() {
                    s += &format!(
                        "processor\t: {i}\nvendor_id\t: HyperFluid\ncpu family\t: 6\nmodel name\t: HyperFluid virtual CPU\n\
                         flags\t\t: fpu tsc cx8 cmov pat clflush mmx fxsr sse sse2 ht syscall nx lm pni ssse3 cx16 sse4_1 sse4_2 popcnt\n\n"
                    );
                } else {
                    s += &format!(
                        "processor\t: {i}\nBogoMIPS\t: 100.00\nFeatures\t: fp asimd pmull crc32 cpuid\n\
                         CPU implementer\t: 0x41\nCPU architecture: 8\nCPU variant\t: 0x0\nCPU part\t: 0xd08\nCPU revision\t: 0\n\n"
                    );
                }
            }
            return Some(s.into_bytes());
        }
        if g == "/proc/config.gz" {
            let k = Some(self.vfs.kernel()).filter(|k| !k.matrix.is_empty())?;
            return Some(crate::kconfig::gzip(crate::kconfig::config(&k.matrix, &k.release).as_bytes()));
        }
        if g == "/proc/mounts" {
            let fixed = MOUNTS.iter().map(|(dev, at, fs, opt)| format!("{dev} {at} {fs} {opt} 0 0\n"));
            let loops = self.vfs.loop_mounts.borrow();
            let loops = loops.iter().map(|(dev, at, fs)| format!("{dev} {at} {fs} ro,dirsync,seclabel,nodev,noatime 0 0\n"));
            let fuse = self.vfs.fuse_mounts.borrow();
            let fuse = fuse.iter().map(|(at, _)| format!("/dev/fuse {at} fuse rw,nosuid,nodev,noexec,noatime,user_id=0,group_id=0,allow_other 0 0\n"));
            return Some(fixed.chain(loops).chain(fuse).collect::<String>().into_bytes());
        }
        if let Some(t) = self.proc_task_path(g) {
            return self.proc_file(&t);
        }
        let rest = g.strip_prefix("/proc/")?;
        let (who, what) = rest.split_once('/')?;
        let me = who == "self" || who == "thread-self" || who.parse::<u64>().ok() == Some(self.pid) || self.threads.iter().any(|t| t.tid.to_string() == who);
        if what == "oom_score_adj" {
            let pid = match self.proc_who(who, true)? {
                None => self.pid,
                Some(k) => self.procs[k].pid,
            };
            return Some(self.oom_adj.get(&pid).map_or(b"0\n".to_vec(), |s| {
                let mut b = vec![0; s.borrow().len()];
                let n = s.borrow().read_at(0, &mut b);
                b.truncate(n);
                b
            }));
        }
        if what == "cgroup" {
            let pid = if me { self.pid } else { who.parse::<u64>().ok().filter(|p| self.procs.iter().any(|q| q.ended.is_none() && q.pid == *p))? };
            return Some(self.vfs.cgroups.borrow().proc_cgroup(pid).into_bytes());
        }
        if what == "attr/current" && (me || self.procs.iter().any(|p| p.ended.is_none() && who.parse::<u64>().ok() == Some(p.pid))) {
            return Some(b"u:r:su:s0\0".to_vec());
        }
        if !me {
            // Another process: what `ps` and ActivityManager read about it
            // (AM checks a provider's process is alive by its stat state).
            // (by pid, or by the tid of one of its threads)
            let id = who.parse::<u64>().ok()?;
            let p = self.procs.iter().find(|p| p.pid == id || p.threads.iter().any(|t| t.tid == id))?;
            let pid = p.pid;
            let live = p.threads.iter().filter(|t| !matches!(t.state, TState::Dead)).count();
            let info = ProcInfo { pid, ppid: p.ppid, exe: &p.exe, threads: live, retired: p.m.retired, cred: &p.cred, zombie: p.ended.is_some(), tracer: self.tracer_of(pid) };
            return match what {
                "stat" => Some(info.stat()),
                "status" => Some(info.status()),
                "cmdline" => Some(format!("{}\0", p.exe).into_bytes()),
                "comm" => Some(format!("{}\n", info.comm()).into_bytes()),
                "maps" if p.ended.is_none() => Some(Self::maps_text(&p.m.mem)),
                _ => None,
            };
        }
        match what {
            "maps" => Some(Self::maps_text(&self.m.mem)),
            "cmdline" => Some(format!("{}\0", self.exe).into_bytes()),
            "comm" => Some(format!("{}\n", self.exe.rsplit('/').next().unwrap_or("").chars().take(15).collect::<String>()).into_bytes()),
            "stat" | "status" => {
                let info = ProcInfo { pid: self.pid, ppid: self.ppid, exe: &self.exe, threads: self.live_threads(), retired: self.m.retired, cred: &self.cred, zombie: false, tracer: self.tracer_of(self.pid) };
                Some(if what == "stat" { info.stat() } else { info.status() })
            }
            "mounts" => self.proc_file("/proc/mounts"),
            w if w.starts_with("ns/") => Some(Vec::new()),
            "mountinfo" => Some(
                MOUNTS
                    .iter()
                    .map(|&(dev, at, fs, opt)| (dev.to_string(), at.to_string(), fs.to_string(), opt))
                    .chain(self.vfs.loop_mounts.borrow().iter().map(|(dev, at, fs)| (dev.clone(), at.clone(), fs.clone(), "ro,nodev,noatime")))
                    .chain(self.vfs.fuse_mounts.borrow().iter().map(|(at, _)| ("/dev/fuse".into(), at.clone(), "fuse".into(), "rw,nosuid,nodev,noexec,noatime")))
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

    /// Whether `path` is under a tmpfs this process mounted.
    fn in_own_tmpfs(&self, path: &str) -> bool {
        self.tmpfs_over.get(&self.pid).is_some_and(|v| v.iter().any(|d| path.strip_prefix(d.as_str()).is_some_and(|r| r.starts_with('/'))))
    }

    /// Print the current thread's call stack (frame-pointer walk) as
    /// `file+offset` lines: `--strace` diagnostics for aborts and faults.
    fn backtrace(&self, why: &str) {
        let c = &self.m.cpu;
        eprintln!("[strace {}] {why} backtrace:", self.tid());
        eprintln!("    #00 pc {}", self.m.mem.symbolize(c.pc));
        // Frame records are (previous frame, return address) on both:
        // x29 and the link register on arm64, rbp on x86-64.
        let mut fp = if self.x64() {
            c.x[5]
        } else {
            eprintln!("    #01 lr {}", self.m.mem.symbolize(c.x[30]));
            c.x[29]
        };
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
            // One namespace of each kind, but for the mount namespaces.
            let id = if ns == "mnt" { self.mnt_ns.get(&self.pid).copied().unwrap_or(FIRST_NS) } else { FIRST_NS };
            return Some(Ok(format!("{ns}:[{id}]")));
        }
        if what == "exe" {
            return Some(Ok(self.exe.clone()));
        }
        let n: i64 = what.strip_prefix("fd/")?.parse().ok()?;
        Some(self.vfs.fd(n).map_err(|_| ENOENT).map(|f| match f.node {
            crate::vfs::Node::Pipe(_) => format!("pipe:[{}]", 4000 + n),
            crate::vfs::Node::Sock(_) if crate::vfs::pty_of(&f.path).is_some() => f.path.split(':').next().unwrap().into(),
            crate::vfs::Node::Sock(_) => format!("socket:[{}]", 5000 + n),
            crate::vfs::Node::Stdin | crate::vfs::Node::Stdout | crate::vfs::Node::Stderr => "/dev/pts/0".into(),
            crate::vfs::Node::Event(_) => "anon_inode:[eventfd]".into(),
            crate::vfs::Node::Timer(_) => "anon_inode:[timerfd]".into(),
            crate::vfs::Node::Signal(_) => "anon_inode:[signalfd]".into(),
            crate::vfs::Node::Epoll(_) => "anon_inode:[eventpoll]".into(),
            _ => f.shown(),
        }))
    }

    /// Android's `/dev/ashmem` ioctls (`ASHMEM_*`).
    fn loop_dev(&self, fd: i64) -> Option<Option<usize>> {
        match self.vfs.fd(fd).ok()?.node {
            crate::vfs::Node::Loop(k) => Some(k),
            _ => None,
        }
    }

    fn pty_ioctl(&mut self, fd: i64, cmd: u64, arg: u64) -> Result<i64, i64> {
        let n = crate::vfs::pty_of(&self.vfs.fd(fd)?.path).ok_or(ENOTTY)?;
        match cmd as u32 {
            0x5401 => {
                // TCGETS: raw, 38400 baud, 8 bits, receiver on
                let mut t = [0u8; 36];
                t[8..12].copy_from_slice(&0xbfu32.to_le_bytes());
                self.write_bytes(arg, &t)?;
            }
            0x5413 => self.write_bytes(arg, &[24, 0, 80, 0, 0, 0, 0, 0])?, // TIOCGWINSZ: 24 x 80
            0x540f => self.write_bytes(arg, &(self.pid as u32).to_le_bytes())?, // TIOCGPGRP
            0x8004_5430 => self.write_bytes(arg, &(n as u32).to_le_bytes())?, // TIOCGPTN
            0x5441 => return self.vfs.open(AT_FDCWD, &format!("/dev/pts/{n}"), arg), // TIOCGPTPEER
            // TCSETS(W, F), TCSBRK, TCXONC, TCFLSH, TIOCSCTTY, TIOCSPGRP,
            // TIOCSWINSZ, TIOCNOTTY, TIOCSPTLCK
            0x5402..=0x5404 | 0x5409..=0x540b | 0x540e | 0x5410 | 0x5414 | 0x5422 | 0x4004_5431 => {}
            _ => return Err(ENOTTY),
        }
        Ok(0)
    }

    fn mapper_ioctl(&mut self, fd: i64, cmd: u64, arg: u64) -> Result<i64, i64> {
        if let crate::vfs::Node::Mapper(Some(k)) = self.vfs.fd(fd)?.node {
            // The mapped device: its size, read-ahead, flushing.
            let sectors: u64 = self.vfs.mapper.borrow().get(k).map_or(0, |d| d.table.iter().map(|t| t.1).sum());
            return match cmd {
                0x8008_1272 => self.write_bytes(arg, &(sectors * 512).to_le_bytes()).map(|_| 0), // BLKGETSIZE64
                0x1261..=0x1263 | 0x125d => Ok(0),
                0x1268 => self.write_bytes(arg, &512u32.to_le_bytes()).map(|_| 0), // BLKSSZGET
                _ => Err(ENOTTY),
            };
        }
        if cmd >> 8 & 0xff != 0xfd {
            return Err(ENOTTY);
        }
        let size = self.read_u32(arg + 12)?;
        let mut b = self.read_bytes(arg, size.min(1 << 20) as u64)?;
        let changed = self.vfs.mapper.borrow_mut().ioctl(cmd & 0xff, &mut b)?;
        self.write_bytes(arg, &b)?;
        if let Some(k) = changed {
            self.vfs.mapped_changed(k);
        }
        Ok(0)
    }

    fn loop_ioctl(&mut self, fd: i64, cmd: u64, arg: u64) -> Result<i64, i64> {
        let dev = self.loop_dev(fd).ok_or(ENOTTY)?;
        let loops = self.vfs.loops.clone();
        let file = |f: i64| Ok((self.vfs.fd(f)?.path.clone(), self.vfs.fstat(f)?.size));
        let (r, effect) = loops.borrow_mut().ioctl(dev, cmd, arg, |n| self.read_bytes(arg, n), file)?;
        match effect {
            crate::loopdev::Effect::None => {}
            crate::loopdev::Effect::Out(b) => self.write_bytes(arg, &b)?,
            crate::loopdev::Effect::Changed => self.vfs.loop_changed(dev.unwrap()),
        }
        Ok(r)
    }

    fn input_client(&self, fd: i64) -> Option<crate::input::Ref> {
        match &self.vfs.fd(fd).ok()?.node {
            crate::vfs::Node::Input(c) => Some(c.clone()),
            _ => None,
        }
    }

    /// EVIOC*: returns how many bytes it filled in, like the kernel.
    fn input_ioctl(&mut self, fd: i64, cmd: u64, arg: u64) -> Result<i64, i64> {
        let c = self.input_client(fd).ok_or(ENOTTY)?;
        let r = c.borrow_mut().ioctl(cmd, |n| self.read_bytes(arg, n))?;
        match r {
            crate::input::Reply::Data(d) => {
                self.write_bytes(arg, &d)?;
                // (The fixed-size ones return 0.)
                Ok(if matches!(cmd & 0xff, 0x01..=0x03 | 0x0a | 0x40..=0x7f) { 0 } else { d.len() as i64 })
            }
            crate::input::Reply::Done => Ok(0),
        }
    }

    /// Give the guest what happened in the display window (looked at every
    /// few ms). True if the window was closed.
    fn host_input(&mut self) -> bool {
        if !crate::input::active() {
            return false;
        }
        let host = self.started.elapsed().as_nanos() as u64;
        if host < self.input_due {
            return false;
        }
        self.input_due = host + 4_000_000;
        crate::hostgl::pump();
        if let Ok(mut h) = self.vfs.gpu.try_borrow_mut() {
            crate::gles::follow_window(&mut h);
        }
        if crate::input::take_dump() {
            self.stall_dump();
        }
        if !crate::input::pending() {
            return false;
        }
        crate::input::deliver(crate::input::Now { mono: self.clock_ns(1), real: self.clock_ns(0), host })
    }

    /// Nothing can run before `next`. Off screen, and while Android boots,
    /// the clock just jumps there. On screen it keeps time with the host's:
    /// wait, unless the guest is behind (it doesn't count the time its
    /// system calls take). False if nothing would ever run again.
    fn idle(&mut self, next: Option<u64>) -> bool {
        let now = self.clock.get();
        if !(crate::input::active() && self.boot_done) && !crate::inet::expecting() {
            self.pace = None;
            return match next {
                Some(d) if d > now => {
                    self.clock.set(d);
                    true
                }
                _ => false,
            };
        }
        let host = self.started.elapsed().as_nanos() as u64;
        // The guest's time that belongs to the host's now. It catches up at
        // most a tenth of a second at once: more would show as a rush.
        let (h0, g0) = *self.pace.get_or_insert((host, now));
        let mut due = g0 + (host - h0);
        if due > now + 100_000_000 {
            self.pace = Some((host, now));
            due = now;
        }
        let to = next.unwrap_or(u64::MAX).max(now);
        if due < to {
            // (A wheel's drag goes on every few ms.)
            let most = if crate::input::pending() { 4_000_000 } else { 100_000_000 };
            crate::hostgl::wait((to - due).min(most));
            self.input_due = 0;
            let (h0, g0) = self.pace.unwrap();
            due = g0 + (self.started.elapsed().as_nanos() as u64 - h0);
        }
        // Within a ms of it counts as there (the wait is no finer).
        self.clock.set(if due + 1_000_000 >= to { to } else { due.max(now) });
        true
    }

    /// While sound plays: the guest's clock counts only the time its programs
    /// run, so it falls behind when it is busy. Put it right.
    fn keep_pace(&mut self) {
        let (host, now) = (self.started.elapsed().as_nanos() as u64, self.clock.get());
        let (h0, g0) = *self.pace.get_or_insert((host, now));
        let due = g0 + (host - h0);
        if due > now + 100_000_000 {
            self.pace = Some((host, now)); // (from before the sound, or a pause)
        } else {
            self.clock.set(due.max(now));
        }
    }

    /// An ALSA device's commands (see [`crate::snd`]).
    fn snd_ioctl(&mut self, fd: i64, cmd: u64, arg: u64) -> Result<Flow, i64> {
        use crate::snd::{Then, size};
        let card = self.vfs.snd(fd).ok_or(EBADF)?;
        let nonblock = self.vfs.fd(fd)?.flags & crate::vfs::O_NONBLOCK != 0;
        let now = self.clock.get();
        let (way, len) = (cmd >> 30 & 3, size(cmd));
        // (PAUSE takes its argument by value.)
        let by_value = cmd & 0xffff == 0x4145;
        let mut data = match (by_value, way) {
            (true, _) => (arg as u32).to_le_bytes().to_vec(),
            (_, 0) => vec![],
            _ => self.read_bytes(arg, len as u64)?,
        };
        let then = card.borrow_mut().ioctl(cmd, &mut data, now, nonblock)?;
        let until = match then {
            Then::Done => now,
            Then::Wait(t) => t,
            Then::Play { from, bytes, .. } => {
                let frames = self.read_bytes(from, bytes)?;
                card.borrow_mut().play(&frames, now)
            }
        };
        if way & 2 != 0 && !by_value {
            self.write_bytes(arg, &data)?;
        } else if cmd & 0xffff == 0x4150 {
            self.write_bytes(arg, &data[..8])?; // how much was written
        }
        Ok(if until > now { self.block(Block::Sleep(until)) } else { Flow::Ret(0) })
    }

    fn is_bt(&self, fd: i64) -> bool {
        self.vfs.fd(fd).is_ok_and(|f| matches!(f.node, crate::vfs::Node::Bt(_)))
    }

    /// Fences: `/dev/goldfish_sync` ('@') and sync files ('>'). Every
    /// fence is signaled (the host's GL work is done when its call returns).
    fn sync_ioctl(&mut self, fd: i64, cmd: u64, arg: u64) -> Result<i64, i64> {
        match (cmd >> 8 & 0xff, cmd & 0xff) {
            // GOLDFISH_SYNC_IOC_QUEUE_WORK {glsync, syncthread, fence_fd_out}
            (0x40, 0) => {
                let f = self.vfs.fence(self.clock_ns(1).max(1))?;
                self.write_bytes(arg + 16, &(f as i32).to_le_bytes())?;
            }
            // SYNC_IOC_MERGE {name[32], fd2, fence_out, flags, pad}
            (0x3e, 3) => {
                let f = self.vfs.fence(self.clock_ns(1).max(1))?;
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
                    // timestamp_ns: when it signaled, on guest CLOCK_MONOTONIC
                    // (SurfaceFlinger takes it as the present time).
                    let ts = self.vfs.fence_time(fd).unwrap_or_else(|| self.clock_ns(1));
                    info[72..80].copy_from_slice(&ts.to_le_bytes());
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
                self.write_bytes(arg + 16, &(off + crate::gpu::PHYS_BASE).to_le_bytes())?;
            }
            11 | 14 => {
                // DEALLOCATE_BLOCK / UNCLAIM_SHARED (offset)
                let off = u64_at(self, 0)?;
                s.borrow_mut().release(off);
            }
            12 => {
                // PING {offset, size, metadata, ...}: the host's answer
                // (metadata) is 0, success.
                self.write_bytes(arg + 16, &0u64.to_le_bytes())?;
            }
            13 => {
                // CLAIM_SHARED {offset, size}: a region the host shares.
                let (off, size) = (u64_at(self, 0)?, u64_at(self, 1)?);
                s.borrow_mut().claim(off, size);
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
        const DONTUNMAP: u64 = 4;
        let (old, old_size, new_size, flags) = (a[0] & crate::memory::TAG_MASK, page_up(a[1]), page_up(a[2]), a[3]);
        if old % PAGE != 0 || new_size == 0 || (flags & (FIXED | DONTUNMAP) != 0 && flags & MAYMOVE == 0) {
            return Err(EINVAL);
        }
        // DONTUNMAP: the pages move, the mapping stays (ART's collector
        // empties its heap that way).
        let stays = flags & DONTUNMAP != 0;
        if stays && old_size != new_size {
            return Err(EINVAL);
        }
        if !self.m.mem.is_mapped(old, old_size) {
            return Err(EFAULT);
        }
        if flags & FIXED == 0 && !stays && new_size <= old_size {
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
        if stays {
            self.m.mem.remap_keep(old, old_size, to);
            return Ok(to as i64);
        }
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
        const LOCK_PI: u64 = 6;
        const UNLOCK_PI: u64 = 7;
        const TRYLOCK_PI: u64 = 8;
        const LOCK_PI2: u64 = 13;
        const WAITERS: u32 = 1 << 31;
        const TID_MASK: u32 = 0x3fff_ffff;
        const EDEADLK: i64 = 35;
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
                self.park(TState::Futex { addr, bitset, deadline })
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
            // Priority-inheritance locks: the word holds the owner's tid (and
            // whether anyone waits). There are no priorities to inherit
            // here, but the kernel does hand the lock over.
            LOCK_PI | LOCK_PI2 | TRYLOCK_PI => {
                let (cur, me) = match self.read_u32(addr) {
                    Ok(v) => (v, self.tid() as u32),
                    Err(e) => return Flow::Ret(-e),
                };
                // (If the owner lets go meanwhile, start over.)
                let set = |s: &mut Self, v: u32| s.m.mem.swap32(addr, cur, v).map_err(|_| EFAULT);
                if cur & TID_MASK == 0 {
                    return match set(self, me | cur & WAITERS) {
                        Ok(true) => Flow::Ret(0),
                        Ok(false) => self.futex(a),
                        Err(e) => Flow::Ret(-e),
                    };
                }
                if cur & TID_MASK == me {
                    return Flow::Ret(-EDEADLK);
                }
                if op == TRYLOCK_PI {
                    return Flow::Ret(-EAGAIN);
                }
                // An absolute time: CLOCK_REALTIME, or the flag's choice.
                let clock = if op == LOCK_PI || a[1] & 256 != 0 { 0 } else { 1 };
                let deadline = match self.read_timespec(a[3]) {
                    Ok(t) => t.map(|ns| ns.saturating_sub(self.clock_ns(clock) - self.clock.get())),
                    Err(e) => return Flow::Ret(-e),
                };
                match set(self, cur | WAITERS) {
                    Ok(true) => {}
                    Ok(false) => return self.futex(a),
                    Err(e) => return Flow::Ret(-e),
                }
                self.park(TState::Futex { addr, bitset: u32::MAX, deadline })
            }
            UNLOCK_PI => {
                match self.read_u32(addr) {
                    Ok(v) if v & TID_MASK != self.tid() as u32 => return Flow::Ret(-EPERM),
                    Err(e) => return Flow::Ret(-e),
                    _ => {}
                }
                let waiting = |t: &Thread| matches!(t.state, TState::Futex { addr: w, .. } if w == addr);
                let mut next = self.threads.iter().filter(|t| waiting(t)).map(|t| t.tid as u32);
                let word = next.next().map_or(0, |tid| tid | if next.next().is_some() { WAITERS } else { 0 });
                if let Err(e) = self.write_bytes(addr, &word.to_le_bytes()) {
                    return Flow::Ret(-e);
                }
                if word != 0 {
                    self.futex_wake(addr, 1, u32::MAX);
                }
                Flow::Ret(0)
            }
            _ => Flow::Ret(-ENOSYS),
        }
    }

    fn clone_thread(&mut self, a: [u64; 6]) -> Flow {
        use clone_flags::*;
        let (flags, stack, ptid, tls, ctid) = (a[0], a[1], a[2], a[3], a[4]);
        let tid = self.next_tid;
        self.next_tid += 1;
        self.m.sync_fp();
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
        let mut th = Thread::new(tid, cpu, clear_tid, mask);
        const CLONE_FILES: u64 = 0x400;
        if a[0] & CLONE_FILES == 0 {
            th.fds = Some(match self.vfs.copy_fds() {
                Ok(t) => t,
                Err(e) => return Flow::Ret(-e),
            });
        }
        self.threads.push(th);
        self.smp.woke = true;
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
        if sig == SIGKILL && target.is_none() && std::env::var_os("HF_STALL_DUMP").is_some() {
            self.stall_dump();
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
        // A signal every eligible thread blocks stays pending (Linux applies
        // the default action only on delivery; rt_sigtimedwait may take it).
        let blocked = sig != SIGKILL && {
            let threads = match target {
                None => &self.threads,
                Some(k) => &self.procs[k].threads,
            };
            let live = |th: &&Thread| !matches!(th.state, TState::Dead);
            let b = bit(sig);
            match tid.and_then(|t| threads.iter().find(|th| th.tid == t)) {
                Some(th) => th.mask & b != 0,
                None => {
                    let mut it = threads.iter().filter(live).peekable();
                    it.peek().is_some() && it.all(|th| th.mask & b != 0)
                }
            }
        };
        if !blocked {
            if sig == SIGKILL || (act.handler == SIG_DFL && default_terminates(sig)) {
                return self.kill_pid(pid, sig as i32);
            }
            if !act.caught() {
                return Flow::Ret(0);
            }
        } else if act.handler == SIG_IGN {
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
        self.waits.poked.push(pid);
        self.nudge(pid);
        Flow::Ret(0)
    }

    /// Put process `pid` in a mount namespace of its own.
    fn new_mnt_ns(&mut self, pid: u64) {
        self.last_ns += 1;
        self.mnt_ns.insert(pid, self.last_ns);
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
        self.m.sync_fp();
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
        if flags & CLONE_NEWNS != 0 {
            self.new_mnt_ns(pid);
        } else if let Some(&id) = self.mnt_ns.get(&self.pid) {
            self.mnt_ns.insert(pid, id);
        }
        self.waits.runnable.insert(pid);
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
            cred: self.cred.clone(),
        });
        self.smp.woke = true;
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
            0 | 5 | 8 | 11 => self.wall_base + self.clock.get(), // REALTIME (and _COARSE, _ALARM, TAI)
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
        match self.read_timespec(a[2]) {
            Ok(t) => self.ppoll_ns(a, t),
            Err(e) => Flow::Ret(-e),
        }
    }

    fn ppoll_ns(&mut self, a: [u64; 6], timeout: Option<u64>) -> Flow {
        let (ptr, n) = (a[0], a[1]);
        if n > 1024 {
            return Flow::Ret(-EINVAL);
        }
        let mut fds = match self.read_bytes(ptr, n * 8) {
            Ok(b) => b,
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
        match self.read_timespec(a[4]) {
            Ok(t) => self.pselect_ns(a, t),
            Err(e) => Flow::Ret(-e),
        }
    }

    fn pselect_ns(&mut self, a: [u64; 6], timeout: Option<u64>) -> Flow {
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
        if matches!(f.node, crate::vfs::Node::File(_) | crate::vfs::Node::Image(..) | crate::vfs::Node::Shm(..) | crate::vfs::Node::Dir(..)) && !f.path.starts_with("/proc/") {
            return Err(EPERM);
        }
        let ready = self.vfs.ready_of(fd)?;
        let (events, data) = if op == 2 {
            (0, 0)
        } else {
            // struct epoll_event: u32 events, then u64 data (packed on x86-64)
            let d = if self.x64() { 4 } else { 8 };
            let b = self.read_bytes(a[3], d as u64 + 8)?;
            (u32::from_le_bytes(b[0..4].try_into().unwrap()), u64::from_le_bytes(b[d..d + 8].try_into().unwrap()))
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
            let x64 = self.x64();
            let mut b = Vec::with_capacity(got.len() * 16);
            for (ev, data) in &got {
                b.extend(ev.to_le_bytes());
                if !x64 {
                    b.extend([0; 4]);
                }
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

    /// An internet address: is it this machine's (loopback, or "any"), and
    /// the port.
    fn read_inet_addr(&self, addr: u64, len: u64) -> Result<(bool, u16), i64> {
        if !(16..=128).contains(&len) {
            return Err(EINVAL);
        }
        let b = self.read_bytes(addr, len)?;
        let v4 = |a: &[u8]| crate::inet::local(<[u8; 4]>::try_from(a).unwrap().into());
        let local = match u16::from_le_bytes([b[0], b[1]]) {
            2 => v4(&b[4..8]),
            10 if len >= 24 => {
                let a = &b[8..24];
                (a[..15] == [0; 15] && a[15] <= 1) || (a[..10] == [0; 10] && a[10..12] == [0xff; 2] && v4(&a[12..]))
            }
            _ => return Err(EAFNOSUPPORT),
        };
        Ok((local, u16::from_be_bytes([b[2], b[3]])))
    }

    /// Store a name of socket `fd` (its own or its peer's): for TCP, the
    /// loopback address once connected, "any" before.
    fn write_sock_name(&mut self, fd: i64, addr: u64, lenp: u64, name: Option<&str>) -> Result<(), i64> {
        if self.vfs.netlink_of(fd).is_some() {
            if addr == 0 || lenp == 0 {
                return Ok(());
            }
            // struct sockaddr_nl: family, -, port, groups. The peer is the
            // kernel: port 0.
            let port: u32 = name.and_then(|n| n.rsplit(':').next()?.parse().ok()).unwrap_or(0);
            let b = [[16, 0, 0, 0], port.to_le_bytes(), [0; 4]].concat();
            let cap = self.read_u32(lenp)? as usize;
            self.write_bytes(addr, &b[..b.len().min(cap)])?;
            return self.write_bytes(lenp, &(b.len() as u32).to_le_bytes());
        }
        let Some(family) = self.vfs.tcp_family(fd) else { return self.write_sockaddr(addr, lenp, name) };
        if addr == 0 || lenp == 0 {
            return Ok(());
        }
        let port: u16 = name.and_then(|n| n.strip_prefix("tcp:")).and_then(|p| p.parse().ok()).unwrap_or(0);
        // (`accept` asks with the listener: its peer is connected.)
        let own = self.vfs.sock(fd)?.name();
        let connected = matches!(self.vfs.sock(fd)?, crate::ipc::Sock::Connected { .. }) || own.as_deref() != name;
        let mut b = family.to_le_bytes().to_vec();
        b.extend(port.to_be_bytes());
        if family == 10 {
            b.resize(28, 0);
            b[23] = connected as u8; // ::1
        } else {
            b.extend(if connected { [127, 0, 0, 1] } else { [0; 4] });
            b.resize(16, 0);
        }
        let cap = self.read_u32(lenp)? as usize;
        self.write_bytes(addr, &b[..b.len().min(cap)])?;
        self.write_bytes(lenp, &(b.len() as u32).to_le_bytes())
    }

    /// Network interface requests (`struct ifreq`: a 16-byte name, then the
    /// value). The only interface is loopback, which is always up.
    fn netif_ioctl(&mut self, cmd: u64, arg: u64) -> Result<i64, i64> {
        const SIOCGIFCONF: u64 = 0x8912;
        if cmd == SIOCGIFCONF {
            // struct ifconf { len, buf }: entries of 40 bytes, for those
            // with an IPv4 address
            let buf = u64::from_le_bytes(self.read_bytes(arg + 8, 8)?.try_into().unwrap());
            let mut all = Vec::new();
            let net = self.vfs.net();
            for (l, (ip, _)) in net.links.iter().filter_map(|l| Some((l, net.address(l.index)?))) {
                let mut e = [0u8; 40];
                e[..l.name.len()].copy_from_slice(l.name.as_bytes());
                e[16] = 2;
                e[20..24].copy_from_slice(&ip);
                all.extend(e);
            }
            drop(net);
            if buf != 0 {
                all.truncate(self.read_u32(arg)? as usize / 40 * 40);
                self.write_bytes(buf, &all)?;
            }
            return self.write_bytes(arg, &(all.len() as u32).to_le_bytes()).map(|_| 0);
        }
        let req = self.read_bytes(arg, 32)?;
        let word = u32::from_le_bytes(req[16..20].try_into().unwrap());
        let mut v = [0u8; 16];
        let mut net = self.vfs.net();
        if cmd == 0x8910 {
            // SIOCGIFNAME: by index
            let l = net.links.iter().find(|l| l.index == word).ok_or(ENODEV)?;
            v[..l.name.len()].copy_from_slice(l.name.as_bytes());
            drop(net);
            return self.write_bytes(arg, &v).map(|_| 0);
        }
        let name = req[..16].split(|&c| c == 0).next().unwrap_or(&[]);
        let index = std::str::from_utf8(name).ok().and_then(|n| net.link_named(n)).ok_or(ENODEV)?.index;
        let address = net.address(index);
        let l = net.links.iter_mut().find(|l| l.index == index).unwrap();
        match cmd {
            0x8913 => v[..2].copy_from_slice(&(l.flags as u16).to_le_bytes()), // SIOCGIFFLAGS
            0x8914 => {
                // SIOCSIFFLAGS
                net.set_flags(index, word & 0xffff, 0xffff);
                return Ok(0);
            }
            0x8915 | 0x891b => {
                // SIOCGIFADDR, SIOCGIFNETMASK
                let (ip, prefix) = address.ok_or(99i64)?; // EADDRNOTAVAIL
                v[0] = 2;
                v[4..8].copy_from_slice(&if cmd == 0x8915 { ip } else { u32::MAX.checked_shl(32 - prefix as u32).unwrap_or(0).to_be_bytes() });
            }
            0x8921 => v[..4].copy_from_slice(&l.mtu.to_le_bytes()), // SIOCGIFMTU
            0x8922 => {
                // SIOCSIFMTU
                l.mtu = word;
                return Ok(0);
            }
            0x8927 => {
                // SIOCGIFHWADDR
                v[..2].copy_from_slice(&l.kind.to_le_bytes());
                v[2..8].copy_from_slice(&l.mac());
            }
            0x8933 => v[..4].copy_from_slice(&l.index.to_le_bytes()), // SIOCGIFINDEX
            0x8916 | 0x891c => return Ok(0), // setting address, mask
            _ => return Err(EINVAL),
        }
        drop(net);
        self.write_bytes(arg + 16, &v).map(|_| 0)
    }

    /// `/dev/tun` (struct ifreq: name, flags).
    fn tun_ioctl(&mut self, tun: &crate::netlink::Tun, cmd: u64, arg: u64) -> Result<i64, i64> {
        const IFF_TUN: u16 = 1;
        match cmd {
            0x400454ca => {
                // TUNSETIFF
                let req = self.read_bytes(arg, 18)?;
                if u16::from_le_bytes([req[16], req[17]]) & 15 != IFF_TUN {
                    return Err(EINVAL); // (no Ethernet tunnels)
                }
                let name = req[..15].split(|&c| c == 0).next().unwrap_or(&[]);
                let name = tun.attach(std::str::from_utf8(name).map_err(|_| EINVAL)?)?;
                let mut b = name.into_bytes();
                b.resize(16, 0);
                self.write_bytes(arg, &b[..16]).map(|_| 0)
            }
            0x800454d2 => {
                // TUNGETIFF: without packet information (0x1000)
                let mut b = tun.name().ok_or(77i64)?.into_bytes();
                b.resize(16, 0);
                b.extend((IFF_TUN | 0x1000).to_le_bytes());
                self.write_bytes(arg, &b).map(|_| 0)
            }
            0x800454cf => self.write_bytes(arg, &((IFF_TUN | 0x1000) as u32).to_le_bytes()).map(|_| 0), // TUNGETFEATURES
            0x400454cc | 0x400454ce | 0x400454d0 => Ok(0), // owner, group, offloads
            _ => Err(EINVAL),
        }
    }

    fn ucred(&self) -> crate::ipc::Peer {
        [self.pid as u32, self.cred.uid[1], self.cred.gid[1]]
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

    /// What a receive with MSG_TRUNC on a netlink socket returns: the whole
    /// size of the message, however little of it is taken.
    fn netlink_size(&mut self, fd: i64, flags: u64) -> Option<usize> {
        const MSG_TRUNC: u64 = 0x20;
        self.vfs.netlink_of(fd).filter(|_| flags & MSG_TRUNC != 0)?;
        self.vfs.pending(fd).ok()
    }

    /// recv/recvfrom/recvmsg: up to `len` bytes, and any descriptors sent with them.
    fn recv(&mut self, fd: i64, len: u64, flags: u64) -> Result<(Vec<u8>, Vec<crate::vfs::Fd>), i64> {
        const MSG_PEEK: u64 = 2;
        let mut buf = vec![0; len.min(1 << 24) as usize];
        let (n, fds) = self.vfs.recv(fd, &mut buf, flags & Self::MSG_DONTWAIT != 0, flags & MSG_PEEK != 0)?;
        buf.truncate(n);
        Ok((buf, fds))
    }

    /// `SO_COOKIE`: a number for the socket (by process and descriptor).
    fn sock_cookie(&self, fd: i64) -> [u8; 8] {
        (self.pid << 20 | fd as u64).to_le_bytes()
    }

    fn getsockopt(&mut self, fd: i64, a: [u64; 6]) -> Result<i64, i64> {
        let tcp = self.vfs.tcp_family(fd);
        let netlink = self.vfs.netlink_of(fd);
        let s = self.vfs.sock(fd)?;
        let (stype, listening, peer) = (s.stype(), matches!(s, crate::ipc::Sock::Listening(_)), s.peer_cred().filter(|_| tcp.is_none()));
        let val: Vec<u8> = match (a[1], a[2]) {
            (1, 3) => (stype as i32).to_le_bytes().to_vec(),                        // SO_TYPE
            (1, 7) | (1, 8) => (crate::ipc::PIPE_CAP as i32).to_le_bytes().to_vec(), // SO_SNDBUF, SO_RCVBUF
            (1, 38) if netlink.is_some() => netlink.unwrap().0.to_le_bytes().to_vec(),
            (1, 39) if netlink.is_some() => 16i32.to_le_bytes().to_vec(),
            (1, 38) => (if tcp.is_some() { 6i32 } else { 0 }).to_le_bytes().to_vec(), // SO_PROTOCOL
            (1, 39) => (tcp.unwrap_or(1) as i32).to_le_bytes().to_vec(),            // SO_DOMAIN
            (1, 57) => self.sock_cookie(fd).to_vec(),                               // SO_COOKIE
            (1, 30) => (listening as i32).to_le_bytes().to_vec(),                   // SO_ACCEPTCONN
            (1, 17) => {
                // SO_PEERCRED (nobody: no such user)
                let who = peer.unwrap_or([0, u32::MAX, u32::MAX]);
                who.iter().flat_map(|w| w.to_le_bytes()).collect()
            }
            _ => 0i32.to_le_bytes().to_vec(), // SO_ERROR and others: 0
        };
        let cap = self.read_u32(a[4])? as usize;
        self.write_bytes(a[3], &val[..val.len().min(cap)])?;
        self.write_bytes(a[4], &(val.len().min(cap) as u32).to_le_bytes())?;
        Ok(0)
    }

    /// Store `struct sockaddr` bytes at `addr`, their length at `lenp`.
    fn put_name(&mut self, addr: u64, lenp: u64, b: &[u8]) -> Result<(), i64> {
        if addr == 0 || lenp == 0 {
            return Ok(());
        }
        let cap = self.read_u32(lenp)? as usize;
        self.write_bytes(addr, &b[..b.len().min(cap)])?;
        self.write_bytes(lenp, &(b.len() as u32).to_le_bytes())
    }

    /// A socket call on UDP, or on TCP to another machine (see
    /// [`crate::inet`]).
    fn net_call(&mut self, n: u64, fd: i64, a: [u64; 6]) -> Flow {
        use crate::inet;
        const MSG_TRUNC: u64 = 0x20;
        let net = self.vfs.net_of(fd).unwrap();
        let (family, stream) = (net.borrow().family, net.borrow().is_stream());
        let flags = match n {
            nr::SENDTO | nr::RECVFROM => a[3],
            nr::SENDMSG | nr::RECVMSG => a[2],
            _ => 0,
        };
        let nb = flags & Self::MSG_DONTWAIT != 0 || self.vfs.fd(fd).is_ok_and(|f| f.flags & crate::vfs::O_NONBLOCK != 0);
        let out_of_time = std::mem::take(&mut self.threads[self.cur].timed_out);
        let addr = |s: &Self, p: u64, len: u64| if len > 128 { Err(EINVAL) } else { inet::parse(&s.read_bytes(p, len)?) };
        // Somewhere else, with no way there?
        let cut_off = |s: &Self, to: Option<std::net::SocketAddrV4>| to.is_some_and(|t| !inet::local(*t.ip())) && !s.vfs.net().online();
        let ret = |r: Result<i64, i64>| Flow::Ret(r.unwrap_or_else(|e| -e));
        match n {
            nr::BIND => ret(addr(self, a[1], a[2]).map_err(|e| if e == ENETUNREACH { EADDRNOTAVAIL } else { e }).and_then(|to| {
                let to = to.ok_or(EINVAL)?;
                if stream {
                    return Err(EINVAL);
                }
                if !inet::local(*to.ip()) && !to.ip().is_multicast() && !to.ip().is_broadcast() {
                    return Err(EADDRNOTAVAIL);
                }
                inet::bind(&net, to.port()).map(|_| 0)
            })),
            nr::CONNECT => {
                if net.borrow().waiting {
                    // This call started it before, and waited.
                    let done = net.borrow_mut().connected();
                    let Some(r) = done else { return self.io_result(fd, -EBLOCK, 0, true) };
                    net.borrow_mut().waiting = false;
                    return ret(r.map(|_| 0));
                }
                let to = match addr(self, a[1], a[2]) {
                    Ok(to) => to,
                    Err(e) => return Flow::Ret(-e),
                };
                if cut_off(self, to) {
                    return Flow::Ret(-ENETUNREACH);
                }
                if !stream && to.is_some() && net.borrow().name().port() == 0 {
                    if let Err(e) = inet::bind(&net, 0) {
                        return Flow::Ret(-e);
                    }
                }
                let r = net.borrow_mut().connect(to);
                if r == Err(inet::EINPROGRESS) && !nb {
                    net.borrow_mut().waiting = true;
                    return self.io_result(fd, -EBLOCK, 0, true);
                }
                ret(r.map(|_| 0))
            }
            nr::GETSOCKNAME | nr::GETPEERNAME => {
                let name = if n == nr::GETSOCKNAME { Ok(net.borrow().name()) } else { net.borrow().peer() };
                ret(name.and_then(|name| self.put_name(a[1], a[2], &inet::sockaddr(family, name))).map(|_| 0))
            }
            nr::SENDTO | nr::SENDMSG => {
                let what = if n == nr::SENDTO {
                    self.read_bytes(a[1], a[2].min(1 << 24)).map(|b| (b, a[4], a[5]))
                } else {
                    self.read_msghdr(a[1]).and_then(|(iov, _)| {
                        let h = self.read_bytes(a[1], 12)?;
                        Ok((self.gather(&iov)?, u64::from_le_bytes(h[..8].try_into().unwrap()), u32::from_le_bytes(h[8..].try_into().unwrap()) as u64))
                    })
                };
                let r = what.and_then(|(data, name, len)| {
                    let to = if stream || name == 0 || len == 0 { None } else { addr(self, name, len)? };
                    if cut_off(self, to.or(net.borrow().peer().ok())) {
                        return Err(ENETUNREACH);
                    }
                    if stream { inet::send(&net, &data) } else { inet::send_to(&net, &data, to) }
                });
                match r {
                    Ok(n) => Flow::Ret(n as i64),
                    Err(EAGAIN) if !nb => self.io_result(fd, -EBLOCK, 0, true),
                    Err(EPIPE) if flags & Self::MSG_NOSIGNAL == 0 => self.io_result(fd, -EPIPE, 0, true),
                    Err(e) => Flow::Ret(-e),
                }
            }
            nr::RECVFROM | nr::RECVMSG => {
                let iov = if n == nr::RECVFROM { Ok(vec![(a[1], a[2])]) } else { self.read_msghdr(a[1]).map(|m| m.0) };
                let iov = match iov {
                    Ok(v) => v,
                    Err(e) => return Flow::Ret(-e),
                };
                let mut buf = vec![0; iov.iter().map(|v| v.1).sum::<u64>().min(1 << 20) as usize];
                let r = net.borrow_mut().recv(&mut buf, flags & 2 != 0); // MSG_PEEK
                let (full, from) = match r {
                    Ok(r) => r,
                    Err(EAGAIN) if !nb && !out_of_time => {
                        let patience = net.borrow().patience;
                        let wait = self.vfs.wait_on(fd, false).into_iter().collect();
                        let deadline = (patience != 0).then(|| self.clock.get() + patience);
                        return self.block(Block::Poll { waits: wait, deadline });
                    }
                    Err(e) => return Flow::Ret(-e),
                };
                buf.truncate(full);
                let from = from.map(|f| inet::sockaddr(family, f));
                let len = if flags & MSG_TRUNC != 0 { full } else { buf.len() };
                ret(self.scatter(&iov, &buf).and_then(|_| {
                    if n == nr::RECVFROM {
                        if let Some(f) = from {
                            self.put_name(a[4], a[5], &f)?;
                        }
                        return Ok(len as i64);
                    }
                    let name = u64::from_le_bytes(self.read_bytes(a[1], 8)?.try_into().unwrap());
                    match from {
                        Some(f) if name != 0 => self.put_name(name, a[1] + 8, &f)?,
                        _ => self.write_bytes(a[1] + 8, &0u32.to_le_bytes())?,
                    }
                    self.write_bytes(a[1] + 40, &0u64.to_le_bytes())?; // no control messages
                    self.write_bytes(a[1] + 48, &(if full > buf.len() { MSG_TRUNC as u32 } else { 0 }).to_le_bytes())?;
                    Ok(len as i64)
                }))
            }
            nr::SHUTDOWN => ret(net.borrow_mut().shutdown(a[1]).map(|_| 0)),
            // UDP's segmentation offloads: not here.
            nr::SETSOCKOPT | nr::GETSOCKOPT if a[1] == 17 => Flow::Ret(-92), // ENOPROTOOPT
            nr::SETSOCKOPT if (a[1], a[2]) == (1, 20) || (a[1], a[2]) == (1, 66) => ret(self.read_bytes(a[3], 16).map(|b| {
                // SO_RCVTIMEO: struct timeval
                let w = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
                net.borrow_mut().patience = w(0).saturating_mul(1_000_000_000).saturating_add(w(8).saturating_mul(1000));
                0
            })),
            nr::SETSOCKOPT => Flow::Ret(0),
            nr::GETSOCKOPT => {
                let val: Vec<u8> = match (a[1], a[2]) {
                    // netd's program and SO_COOKIE.
                    (1, 0x0ad0_1d01) => vec![0; 8],
                    (1, 57) => self.sock_cookie(fd).to_vec(),
                    (1, 20) => {
                        let p = net.borrow().patience;
                        [(p / 1_000_000_000).to_le_bytes(), (p % 1_000_000_000 / 1000).to_le_bytes()].concat()
                    }
                    // TCP_INFO: established, and nothing measured.
                    (6, 11) => [vec![1], vec![0; 231]].concat(),
                    (l, o) => {
                        let v = match (l, o) {
                            (1, 3) => 2 - stream as i64,                    // SO_TYPE
                            (1, 4) => net.borrow_mut().take_error(),        // SO_ERROR
                            (1, 7 | 8) => 212_992,                          // SO_SNDBUF, SO_RCVBUF
                            (1, 38) => if stream { 6 } else { 17 },         // SO_PROTOCOL
                            (1, 39) => family as i64,                       // SO_DOMAIN
                            (6, 2) => 1448,                                 // TCP_MAXSEG
                            (0, 14) | (41, 24) => 1500,                     // IP_MTU, IPV6_MTU
                            _ => 0,
                        };
                        (v as i32).to_le_bytes().to_vec()
                    }
                };
                ret(self.read_u32(a[4]).and_then(|cap| {
                    let k = val.len().min(cap as usize);
                    if a[2] == 0x0ad0_1d01 && k < 8 {
                        return Err(EPERM);
                    }
                    self.write_bytes(a[3], &val[..k])?;
                    self.write_bytes(a[4], &(k as u32).to_le_bytes()).map(|_| 0)
                }))
            }
            _ => Flow::Ret(if stream { -EINVAL } else { -EOPNOTSUPP }), // listen, accept
        }
    }

    /// A socket call on a raw internet socket: it can be bound and
    /// configured but reaches nothing; it carries netfilter's table
    /// interface (`iptables`).
    fn inet_call(&mut self, n: u64, fd: i64, a: [u64; 6]) -> Result<i64, i64> {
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
            // netd's check that its getsockopt program is attached, and what
            // that program answers on this kernel version: the 8 bytes it
            // keeps for the socket (none yet), or refusal of a short buffer.
            nr::GETSOCKOPT if (a[1], a[2]) == (1, 0x0ad0_1d01) => {
                if self.read_u32(a[4])? < 8 {
                    return Err(EPERM);
                }
                self.write_bytes(a[3], &[0; 8])?;
                self.write_bytes(a[4], &8u32.to_le_bytes())?;
                Ok(0)
            }
            nr::GETSOCKOPT if (a[1], a[2]) == (1, 57) => {
                if self.read_u32(a[4])? < 8 {
                    return Err(EINVAL);
                }
                self.write_bytes(a[3], &self.sock_cookie(fd))?;
                self.write_bytes(a[4], &8u32.to_le_bytes())?;
                Ok(0)
            }
            _ => {
                // SO_TYPE, SO_PROTOCOL, SO_DOMAIN, and 0 for the rest
                // (SO_ERROR included).
                let val = match (a[1], a[2]) {
                    (1, 3) => stype as i32,
                    (1, 38) if stype == 2 => 17, // UDP
                    (1, 39) => family as i32,
                    _ => 0,
                };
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
            3 => match self.pidfd(a[1] as i32 as i64) {
                Ok(pid) => pid as i64, // P_PIDFD
                Err(e) => return Flow::Ret(-e),
            },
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
        let stopped = self.tracees(me, want).find(|t| t.1).map(|t| t.0);
        if let Some(tid) = stopped {
            let status = self.take_stop(tid);
            if a[1] != 0 {
                if let Err(e) = self.write_bytes(a[1], &status.to_le_bytes()) {
                    return Flow::Ret(-e);
                }
            }
            return Flow::Ret(tid as i64);
        }
        let mine = |p: &Parked| p.ppid == me && (want < 0 || p.pid == want as u64);
        if !self.procs.iter().any(mine) && !self.tracees(me, want).any(|(tid, _)| self.traced_lives(tid)) {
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

    /// `a`: path (from directory `dir`), argv, envp, and execveat's flags.
    fn execve(&mut self, dir: i64, a: [u64; 6]) -> Flow {
        match self.try_execve(dir, a) {
            Ok(()) => Flow::Keep,
            Err(e) => Flow::Ret(-e),
        }
    }

    fn try_execve(&mut self, dir: i64, a: [u64; 6]) -> Result<(), i64> {
        let mut path = self.read_cstr(a[0])?;
        if path.is_empty() && a[3] & 0x1000 != 0 {
            path = self.vfs.fd(dir)?.path.clone(); // AT_EMPTY_PATH: the open file itself
        }
        let mut argv = self.read_strv(a[1])?;
        let envp = self.read_strv(a[2])?;
        let gpath = self.vfs.resolve(dir, &path)?;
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
        self.land(self.pid);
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
        self.drop_timers(self.pid);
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
        TIMER_CREATE => "timer_create",
        TIMER_SETTIME => "timer_settime",
        TIMER_GETTIME => "timer_gettime",
        TIMER_GETOVERRUN => "timer_getoverrun",
        TIMER_DELETE => "timer_delete",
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
        EXECVEAT => "execveat",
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

#[cfg(test)]
mod proc_tests {
    use super::*;

    fn two_procs() -> (Process, u64) {
        let m = crate::boot_raw(0x40_0000, 1 << 20, &[0; 16]).unwrap();
        let mut p = Process::from_machine(m, 0x40_0010);
        p.exe = "/system/bin/app_process64".into();
        let Flow::Ret(child) = p.fork([17, 0, 0, 0, 0, 0]) else { panic!("fork") };
        (p, child as u64)
    }

    /// A socket that is shut down stays in its epoll set (adbd aborts if it
    /// can't take it out), and wakes it.
    #[test]
    fn a_shut_down_socket_stays_watched() {
        const BUF: u64 = 0x40_8000;
        let (mut p, _) = two_procs();
        let mut call = |n: u64, a: [u64; 6]| match p.dispatch(n, a, &mut Vec::new()) {
            Flow::Ret(v) => v,
            _ => panic!("syscall {n} didn't return"),
        };
        let ep = call(nr::EPOLL_CREATE1, [0; 6]) as u64;
        assert_eq!(call(nr::SOCKETPAIR, [1, 1, 0, BUF, 0, 0]), 0);
        let fd = ep + 1;
        assert_eq!(call(nr::EPOLL_CTL, [ep, 1, fd, BUF + 64, 0, 0]), 0);
        assert_eq!(call(nr::EPOLL_PWAIT, [ep, BUF, 4, 0, 0, 0]), 0, "quiet");
        assert_eq!(call(nr::SHUTDOWN, [fd, 2, 0, 0, 0, 0]), 0);
        assert_eq!(call(nr::EPOLL_PWAIT, [ep, BUF, 4, 0, 0, 0]), 1, "hung up");
        assert_eq!(call(nr::EPOLL_CTL, [ep, 2, fd, 0, 0, 0]), 0);
        assert_eq!(call(nr::EPOLL_CTL, [ep, 2, fd, 0, 0, 0]), -ENOENT);
    }

    #[test]
    fn netlink_requests_are_answered() {
        const BUF: u64 = 0x40_8000;
        let (mut p, _) = two_procs();
        let call = |p: &mut Process, n: u64, a: [u64; 6]| match p.dispatch(n, a, &mut Vec::new()) {
            Flow::Ret(v) => v,
            _ => panic!("syscall {n} didn't return"),
        };
        let fd = call(&mut p, nr::SOCKET, [16, 2, 0, 0, 0, 0]) as u64;
        p.write_bytes(BUF, &[16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        assert_eq!(call(&mut p, nr::CONNECT, [fd, BUF, 12, 0, 0, 0]), 0);
        assert_eq!(p.vfs.poll(fd as i64, 1), 0);
        // RTM_GETRULE, a dump, of IPv4.
        let m = [29u32.to_le_bytes(), [34, 0, 1, 3], 5u32.to_le_bytes(), [0; 4], [2, 0, 0, 0], [0; 4], [0; 4]].concat();
        p.write_bytes(BUF, &m).unwrap();
        p.write_bytes(BUF, &28u32.to_le_bytes()).unwrap();
        assert_eq!(call(&mut p, nr::SENDTO, [fd, BUF, 28, 0, 0, 0]), 28);
        assert_eq!(p.vfs.poll(fd as i64, 1), 1);
        // Its size first, then the message, and who sent it.
        let size = call(&mut p, nr::RECVFROM, [fd, 0, 0, 0x22, 0, 0]);
        assert!(size > 100, "{size}");
        p.write_bytes(BUF + 3000, &12u32.to_le_bytes()).unwrap();
        assert_eq!(call(&mut p, nr::RECVFROM, [fd, BUF, 2000, 0, BUF + 2000, BUF + 3000]), size);
        assert_eq!(p.read_u32(BUF + 4).unwrap(), 2 << 16 | 32, "RTM_NEWRULE, of several");
        assert_eq!((p.read_u32(BUF + 2000), p.read_u32(BUF + 2004)), (Ok(16), Ok(0)));
        assert_eq!(call(&mut p, nr::RECVFROM, [fd, BUF, 2000, 0, 0, 0]), 20);
        assert_eq!(p.read_u32(BUF + 4).unwrap() & 0xffff, 3, "NLMSG_DONE");
        assert_eq!(call(&mut p, nr::RECVFROM, [fd, BUF, 2000, 0x40, 0, 0]), -EAGAIN);
    }

    #[test]
    fn stat_follows_proc_links_to_open_files() {
        let (mut p, _) = two_procs();
        let path = |fd: i64| format!("/proc/self/fd/{fd}");
        let kind = |p: &Process, fd, flags| p.stat_at(AT_FDCWD, &path(fd), flags).map(|s| s.mode & 0o170000);
        let fd = p.vfs.fence(1).unwrap();
        assert!(p.stat_at(AT_FDCWD, &path(fd), 0).is_ok(), "an open file without a path");
        assert_eq!(kind(&p, fd, 0), p.vfs.fstat(fd).map(|s| s.mode & 0o170000));
        assert_eq!(kind(&p, 999, 0), Err(ENOENT));
    }

    #[test]
    fn other_processes_have_proc_directories() {
        let (mut p, child) = two_procs();
        let me = p.pid;
        let names = |v: Option<Vec<(String, u8)>>| v.unwrap().into_iter().map(|e| e.0).collect::<Vec<_>>();
        let all = names(p.proc_dir("/proc"));
        assert!(all.contains(&me.to_string()) && all.contains(&child.to_string()));
        assert!(names(p.proc_dir(&format!("/proc/{child}"))).contains(&"task".to_string()));
        assert_eq!(names(p.proc_dir(&format!("/proc/{child}/task"))), vec![child.to_string()]);
        assert!(names(p.proc_dir(&format!("/proc/{child}/task/{child}"))).contains(&"stat".to_string()));
        assert!(p.proc_dir("/proc/9999").is_none() && p.proc_dir("/proc/9999/task").is_none());
        let stat = p.proc_file(&format!("/proc/{child}/task/{child}/stat")).unwrap();
        assert!(String::from_utf8(stat).unwrap().starts_with(&format!("{child} (app_process64) R {me} ")));
        assert!(p.proc_file(&format!("/proc/{child}/maps")).is_some_and(|m| !m.is_empty()));
        assert_eq!(p.proc_file(&format!("/proc/{child}/comm")).unwrap(), b"app_process64\n");
        assert!(p.proc_file("/proc/9999/stat").is_none());

        // oom_score_adj: kept per process, written by others.
        assert_eq!(p.proc_file(&format!("/proc/{child}/oom_score_adj")).unwrap(), b"0\n");
        let path = format!("/proc/{child}/oom_score_adj");
        let o = p.oom_file(&path, true).unwrap();
        let fd = p.vfs.open_shared(&path, o, 1).unwrap();
        p.vfs.pwrite(fd, b"-1000\n", 0).unwrap();
        assert!(!p.in_background(child) && !p.in_background(me));
        assert_eq!(p.proc_file(&path).unwrap(), b"-1000\n");
        let o = p.oom_file(&path, true).unwrap();
        let fd = p.vfs.open_shared(&path, o, 1).unwrap();
        p.vfs.pwrite(fd, b"900", 0).unwrap();
        p.oom_file(&path, false).unwrap();
        assert_eq!(p.proc_file(&path).unwrap(), b"900\n");
        assert!(p.in_background(child) && !p.in_background(me));
        assert_eq!(p.proc_file("/proc/self/oom_score_adj").unwrap(), b"0\n");
        assert!(p.oom_file("/proc/9999/oom_score_adj", false).is_none());
    }
}
