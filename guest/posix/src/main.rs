//! HyperFluid POSIX guest test: files, threads, processes, signals, poll,
//! time, eventfd/timerfd/epoll, Unix sockets (incl. passing descriptors) and
//! shared memory, through raw Linux syscalls.
//!
//! Expects to run with a guest root that contains `/input.txt` (written by
//! the host test) and a copy of itself as `/posix` (for `execve`). Writes
//! `/out.txt`, which the host test checks afterwards.
//! Exit status = number of failed checks.

#![no_std]
#![no_main]

extern crate alloc;

#[path = "../../common/rt.rs"]
mod rt;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::arch::asm;
use core::hint::black_box;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::*};
use rt::{syscall6, thread_exit};

const AT_FDCWD: u64 = -100i64 as u64;
const O_RDONLY: u64 = 0;
const O_WRONLY: u64 = 1;
const O_RDWR: u64 = 2;
const O_CREAT: u64 = 0o100;
const O_TRUNC: u64 = 0o1000;
const O_DIRECTORY: u64 = 0o40000;
const ENOENT: i64 = 2;

fn sys(n: u64, a: [u64; 6]) -> i64 {
    unsafe { syscall6(n, a[0], a[1], a[2], a[3], a[4], a[5]) }
}
fn c(s: &str) -> Vec<u8> {
    let mut v = s.as_bytes().to_vec();
    v.push(0);
    v
}
fn open(path: &str, flags: u64) -> i64 {
    let p = c(path);
    sys(56, [AT_FDCWD, p.as_ptr() as u64, flags, 0o644, 0, 0])
}
fn read(fd: i64, buf: &mut [u8]) -> i64 {
    sys(63, [fd as u64, buf.as_mut_ptr() as u64, buf.len() as u64, 0, 0, 0])
}
fn write(fd: i64, buf: &[u8]) -> i64 {
    sys(64, [fd as u64, buf.as_ptr() as u64, buf.len() as u64, 0, 0, 0])
}
fn close(fd: i64) -> i64 {
    sys(57, [fd as u64, 0, 0, 0, 0, 0])
}
fn lseek(fd: i64, off: i64, whence: u64) -> i64 {
    sys(62, [fd as u64, off as u64, whence, 0, 0, 0])
}
fn file_size(fd: i64) -> i64 {
    let mut st = [0u8; 128];
    let r = sys(80, [fd as u64, st.as_mut_ptr() as u64, 0, 0, 0, 0]);
    if r < 0 {
        return r;
    }
    i64::from_le_bytes(st[48..56].try_into().unwrap())
}
fn path_op(n: u64, path: &str, extra: u64) -> i64 {
    let p = c(path);
    sys(n, [AT_FDCWD, p.as_ptr() as u64, extra, 0, 0, 0])
}
fn mmap(len: u64, prot: u64, flags: u64, fd: i64) -> i64 {
    sys(222, [0, len, prot, flags, fd as u64, 0])
}
fn futex_wait(a: &AtomicU32, val: u32) {
    sys(98, [a as *const _ as u64, 0 | 128, val as u64, 0, 0, 0]);
}
fn futex_wake(a: &AtomicU32, n: u32) {
    sys(98, [a as *const _ as u64, 1 | 128, n as u64, 0, 0, 0]);
}
fn fork() -> i64 {
    sys(220, [17, 0, 0, 0, 0, 0]) // clone(SIGCHLD): a new process
}
fn pipe(flags: u64) -> (i64, i64) {
    let mut fds = [0i32; 2];
    let r = sys(59, [fds.as_mut_ptr() as u64, flags, 0, 0, 0, 0]);
    assert!(r == 0);
    (fds[0] as i64, fds[1] as i64)
}
/// wait4(pid): (reaped pid, status word).
fn wait(pid: i64, options: u64) -> (i64, u32) {
    let mut status = 0u32;
    let r = sys(260, [pid as u64, &mut status as *mut u32 as u64, options, 0, 0, 0]);
    (r, status)
}
// ---------------------------------------------------------------- signals

const SIGUSR1: u64 = 10;
const SIGSEGV: u64 = 11;
const SIGCHLD: u64 = 17;
const SA_SIGINFO: u64 = 4;
const SA_RESTORER: u64 = 0x0400_0000;
const SA_ONSTACK: u64 = 0x0800_0000;
const SA_RESTART: u64 = 0x1000_0000;
const EINTR: i64 = 4;

// What libc's sa_restorer does: return from the handler via rt_sigreturn.
core::arch::global_asm!(".global hf_restorer", "hf_restorer:", "mov x8, #139", "svc #0");
extern "C" {
    fn hf_restorer();
}

fn sigaction(sig: u64, handler: usize, flags: u64) -> i64 {
    let act = [handler as u64, flags | SA_SIGINFO | SA_RESTORER, hf_restorer as *const () as usize as u64, 0];
    sys(134, [sig, act.as_ptr() as u64, 0, 8, 0, 0])
}
fn sigprocmask(how: u64, set: u64) -> u64 {
    let mut old = 0u64;
    let set_ptr = if how == 99 { 0 } else { &set as *const u64 as u64 };
    sys(135, [how % 99, set_ptr, &mut old as *mut u64 as u64, 8, 0, 0]);
    old
}
fn current_mask() -> u64 {
    sigprocmask(99, 0)
}
fn kill(pid: i64, sig: u64) -> i64 {
    sys(129, [pid as u64, sig, 0, 0, 0, 0])
}
fn bit(sig: u64) -> u64 {
    1 << (sig - 1)
}

static USR1_COUNT: AtomicU64 = AtomicU64::new(0);
static USR1_SP: AtomicU64 = AtomicU64::new(0);
static CHLD_COUNT: AtomicU64 = AtomicU64::new(0);
static SEGV_ADDR: AtomicU64 = AtomicU64::new(0);

extern "C" fn on_usr1(sig: i32, _info: *const u8, _uc: *mut u8) {
    let sp: u64;
    unsafe { asm!("mov {}, sp", out(reg) sp) };
    USR1_SP.store(sp, Relaxed);
    if sig == 10 {
        USR1_COUNT.fetch_add(1, Relaxed);
    }
}
extern "C" fn on_chld(_sig: i32, _info: *const u8, _uc: *mut u8) {
    CHLD_COUNT.fetch_add(1, Relaxed);
}
/// Records the fault address and resumes after the faulting instruction,
/// the way Android's runtime turns null dereferences into exceptions.
extern "C" fn on_segv(_sig: i32, info: *const u8, uc: *mut u8) {
    unsafe {
        SEGV_ADDR.store(*(info.add(16) as *const u64), Relaxed); // si_addr
        *(uc.add(176 + 264) as *mut u64) += 4; // uc_mcontext.pc
    }
}

fn ppoll(fds: &mut [[i16; 4]], timeout_ns: Option<u64>) -> i64 {
    let ts = timeout_ns.map(|ns| [ns / 1_000_000_000, ns % 1_000_000_000]);
    let tp = ts.as_ref().map_or(0, |t| t.as_ptr() as u64);
    sys(73, [fds.as_mut_ptr() as u64, fds.len() as u64, tp, 0, 8, 0])
}
fn pollfd(fd: i64, events: i16) -> [i16; 4] {
    [fd as i16, (fd >> 16) as i16, events, 0] // {int fd; short events; short revents}
}

// ---------------------------------------------------------------- time, epoll, sockets

const MS: u64 = 1_000_000;
const EAGAIN: i64 = 11;

fn now_ns() -> u64 {
    let mut ts = [0u64; 2];
    sys(113, [1, ts.as_mut_ptr() as u64, 0, 0, 0, 0]); // clock_gettime(CLOCK_MONOTONIC)
    ts[0] * 1_000_000_000 + ts[1]
}
fn sleep_ns(ns: u64) -> i64 {
    let ts = [ns / 1_000_000_000, ns % 1_000_000_000];
    sys(101, [ts.as_ptr() as u64, 0, 0, 0, 0, 0])
}
fn read_u64(fd: i64) -> i64 {
    let mut b = [0u8; 8];
    let n = read(fd, &mut b);
    if n < 0 {
        n
    } else {
        u64::from_le_bytes(b) as i64
    }
}
fn write_u64(fd: i64, v: u64) -> i64 {
    write(fd, &v.to_le_bytes())
}
fn timerfd_arm(fd: i64, value: u64, interval: u64) -> i64 {
    let its = [interval / 1_000_000_000, interval % 1_000_000_000, value / 1_000_000_000, value % 1_000_000_000];
    sys(86, [fd as u64, 0, its.as_ptr() as u64, 0, 0, 0])
}
fn epoll_add(ep: i64, fd: i64, events: u32, data: u64) -> i64 {
    let ev = [events as u64, data];
    sys(21, [ep as u64, 1, fd as u64, ev.as_ptr() as u64, 0, 0])
}
/// epoll_pwait: (count, [(events, data)]).
fn epoll_wait(ep: i64, timeout_ms: i32) -> (i64, Vec<(u32, u64)>) {
    let mut evs = [[0u64; 2]; 8];
    let n = sys(22, [ep as u64, evs.as_mut_ptr() as u64, 8, timeout_ms as i64 as u64, 0, 8]);
    (n, evs[..n.max(0) as usize].iter().map(|e| (e[0] as u32, e[1])).collect())
}
fn socketpair(ty: u64) -> (i64, i64) {
    let mut sv = [0i32; 2];
    let r = sys(199, [1, ty, 0, sv.as_mut_ptr() as u64, 0, 0]);
    assert!(r == 0);
    (sv[0] as i64, sv[1] as i64)
}
/// A sockaddr_un for `name` ("@x" = abstract); returns (bytes, length).
fn sockaddr(name: &str) -> ([u8; 110], u64) {
    let mut a = [0u8; 110];
    a[0] = 1; // AF_UNIX
    let b = name.as_bytes();
    if let Some(rest) = name.strip_prefix('@') {
        a[3..3 + rest.len()].copy_from_slice(rest.as_bytes());
        (a, 3 + rest.len() as u64)
    } else {
        a[2..2 + b.len()].copy_from_slice(b);
        (a, 2 + b.len() as u64 + 1)
    }
}
fn connect_to(name: &str) -> i64 {
    let s = sys(198, [1, 1, 0, 0, 0, 0]);
    let (a, len) = sockaddr(name);
    let r = sys(203, [s as u64, a.as_ptr() as u64, len, 0, 0, 0]);
    if r < 0 {
        close(s);
        return r;
    }
    s
}

/// sendmsg with descriptors attached (SCM_RIGHTS).
fn send_fds(sock: i64, data: &[u8], fds: &[i32]) -> i64 {
    let iov = [data.as_ptr() as u64, data.len() as u64];
    let mut ctl = [0u64; 8];
    ctl[0] = 16 + 4 * fds.len() as u64;
    ctl[1] = 1 | (1 << 32); // SOL_SOCKET, SCM_RIGHTS
    for (i, &fd) in fds.iter().enumerate() {
        let w = &mut ctl[2 + i / 2];
        *w |= (fd as u32 as u64) << (32 * (i % 2));
    }
    let msg = [0u64, 0, iov.as_ptr() as u64, 1, ctl.as_ptr() as u64, (16 + 4 * fds.len() as u64 + 7) & !7, 0];
    sys(211, [sock as u64, msg.as_ptr() as u64, 0, 0, 0, 0])
}
/// recvmsg with room for `room` descriptors: (bytes, descriptors, msg_flags).
fn recv_fds(sock: i64, buf: &mut [u8], room: usize, flags: u64) -> (i64, Vec<i32>, u32) {
    let iov = [buf.as_mut_ptr() as u64, buf.len() as u64];
    let mut ctl = [0u64; 8];
    let mut msg = [0u64, 0, iov.as_ptr() as u64, 1, ctl.as_mut_ptr() as u64, 16 + 4 * room as u64, 0];
    let n = sys(212, [sock as u64, msg.as_mut_ptr() as u64, flags, 0, 0, 0]);
    let mut fds = Vec::new();
    if msg[5] >= 16 && ctl[1] == 1 | (1 << 32) {
        for i in 0..(ctl[0] as usize - 16) / 4 {
            fds.push((ctl[2 + i / 2] >> (32 * (i % 2))) as u32 as i32);
        }
    }
    (n, fds, msg[6] as u32)
}

const PROT_RW: u64 = 3;
const MAP_SHARED: u64 = 1;
const MAP_PRIVATE: u64 = 2;
const MAP_ANON: u64 = 0x20;
const EPERM: i64 = 1;

/// A u32 in shared memory at `addr`.
fn at32(addr: i64) -> &'static AtomicU32 {
    unsafe { &*(addr as *const AtomicU32) }
}
/// Futex ops without FUTEX_PRIVATE: they work across processes.
fn shared_wait(a: &AtomicU32, val: u32) -> i64 {
    sys(98, [a as *const _ as u64, 0, val as u64, 0, 0, 0])
}
fn shared_wake(a: &AtomicU32) -> i64 {
    sys(98, [a as *const _ as u64, 1, i32::MAX as u64, 0, 0, 0])
}
fn memfd(name: &str, flags: u64) -> i64 {
    let n = c(name);
    sys(279, [n.as_ptr() as u64, flags, 0, 0, 0, 0])
}
fn pread(fd: i64, buf: &mut [u8], off: u64) -> i64 {
    sys(67, [fd as u64, buf.as_mut_ptr() as u64, buf.len() as u64, off, 0, 0])
}

fn exit_now(code: i32) -> ! {
    sys(94, [code as u64, 0, 0, 0, 0, 0]);
    unreachable!()
}

fn read_all(path: &str) -> Option<Vec<u8>> {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 64];
    loop {
        let n = read(fd, &mut buf);
        if n <= 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    close(fd);
    Some(out)
}

// ---------------------------------------------------------------- threads

/// Futex mutex (Drepper's "mutex2"): 0 unlocked, 1 locked, 2 locked + waiters.
struct Mutex(AtomicU32);
static CONTENDED: AtomicU64 = AtomicU64::new(0);

impl Mutex {
    fn lock(&self) {
        if self.0.compare_exchange(0, 1, Acquire, Relaxed).is_ok() {
            return;
        }
        CONTENDED.fetch_add(1, Relaxed);
        while self.0.swap(2, Acquire) != 0 {
            futex_wait(&self.0, 2);
        }
    }
    fn unlock(&self) {
        if self.0.swap(0, Release) == 2 {
            futex_wake(&self.0, 1);
        }
    }
}

static LOCK: Mutex = Mutex(AtomicU32::new(0));
static mut COUNTER: u64 = 0;
const PER_THREAD: u64 = 5000;
const THREADS: usize = 4;
static TIDS: [AtomicU32; THREADS] = [const { AtomicU32::new(0) }; THREADS];
static SEEN_TIDS: [AtomicU32; THREADS] = [const { AtomicU32::new(0) }; THREADS];

extern "C" fn worker(idx: usize) -> ! {
    SEEN_TIDS[idx].store(sys(178, [0; 6]) as u32, Relaxed); // gettid
    sys(124, [0; 6]); // sched_yield: let the other threads start too
    for _ in 0..PER_THREAD {
        LOCK.lock();
        // A deliberately non-atomic read-modify-write with work in between:
        // only correct if the mutex really excludes the other threads.
        unsafe {
            let v = core::ptr::read_volatile(&raw const COUNTER);
            let mut spin = black_box(0u64);
            for k in 0..8 {
                spin = spin.wrapping_add(k);
            }
            black_box(spin);
            core::ptr::write_volatile(&raw mut COUNTER, v + 1);
        }
        LOCK.unlock();
    }
    thread_exit(0)
}

/// Start a thread running `f(arg)` on `stack_top`; `ctid` is cleared and woken at exit.
unsafe fn spawn(stack_top: u64, ctid: &AtomicU32, f: extern "C" fn(usize) -> !, arg: usize) -> i64 {
    const FLAGS: u64 = 0x100 | 0x200 | 0x400 | 0x800 | 0x10000 | 0x40000 | 0x200000 | 0x1000000;
    let sp = (stack_top - 16) as *mut usize;
    sp.write(f as usize);
    sp.add(1).write(arg);
    let r: i64;
    asm!(
        "svc 0",
        "cbnz x0, 2f",
        // child: pop (f, arg) from the new stack and call f(arg)
        "ldp x1, x0, [sp], #16",
        "blr x1",
        "2:",
        inlateout("x0") FLAGS => r,
        inlateout("x1") sp as u64 => _,
        inlateout("x2") 0u64 => _,
        inlateout("x3") 0u64 => _,
        inlateout("x4") ctid as *const _ as u64 => _,
        inlateout("x8") 220u64 => _,
        clobber_abi("C"),
    );
    r
}

/// Mode used by the execve check: `/posix exec-child <fd>` exits 33 when
/// `fd` (opened O_CLOEXEC before exec) was closed by the exec, else 34.
fn exec_child(args: &[&str]) -> i32 {
    let fd: u64 = args[2].parse().unwrap_or(0);
    if sys(25, [fd, 1, 0, 0, 0, 0]) == -9 { 33 } else { 34 } // fcntl(F_GETFD) == EBADF
}

fn main(args: &[&str]) -> i32 {
    if args.len() >= 3 && args[1] == "exec-child" {
        return exec_child(args);
    }
    let mut failures = 0;
    let mut check = |name: &str, ok: bool| {
        println!("[{}] {name}", if ok { " ok " } else { "FAIL" });
        if !ok {
            failures += 1;
        }
    };

    // ---------------- files
    let input = read_all("/input.txt");
    check("read a file planted by the host", input.as_deref() == Some(&b"seed file from the host\n"[..]));
    check("missing file gives ENOENT", open("/no/such/file", O_RDONLY) == -ENOENT);

    let r = path_op(34, "/work", 0o755); // mkdirat
    check("mkdir /work", r == 0 || r == -17);
    let msg = b"hello hyperfluid\n";
    let fd = open("/work/a.txt", O_RDWR | O_CREAT | O_TRUNC);
    check("create /work/a.txt", fd >= 3);
    check("write", write(fd, msg) == msg.len() as i64);
    check("lseek to start", lseek(fd, 0, 0) == 0);
    let mut buf = [0u8; 64];
    let n = read(fd, &mut buf);
    check("read back what was written", n == msg.len() as i64 && &buf[..n as usize] == msg);
    check("fstat size", file_size(fd) == msg.len() as i64);
    check("lseek to end", lseek(fd, 0, 2) == msg.len() as i64);
    close(fd);

    let w = c("/work");
    check("chdir /work", sys(49, [w.as_ptr() as u64, 0, 0, 0, 0, 0]) == 0);
    let mut cwd = [0u8; 64];
    let k = sys(17, [cwd.as_mut_ptr() as u64, 64, 0, 0, 0, 0]);
    check("getcwd is /work", k > 0 && &cwd[..5] == b"/work");
    check("relative open", read_all("a.txt").as_deref() == Some(&msg[..]));

    let dfd = open("/work", O_RDONLY | O_DIRECTORY);
    let mut dents = [0u8; 512];
    let dn = sys(61, [dfd as u64, dents.as_mut_ptr() as u64, 512, 0, 0, 0]);
    let mut names = Vec::new();
    let mut off = 0;
    while off < dn.max(0) as usize {
        let reclen = u16::from_le_bytes([dents[off + 16], dents[off + 17]]) as usize;
        let name = &dents[off + 19..off + reclen];
        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        names.push(String::from_utf8_lossy(&name[..end]).into_owned());
        off += reclen;
    }
    close(dfd);
    check("getdents64 lists ., .. and a.txt", names.iter().any(|n| n == "a.txt") && names.iter().any(|n| n == "."));

    let fd = open("/input.txt", O_RDONLY);
    let p = mmap(4096, 1, 2, fd); // PROT_READ, MAP_PRIVATE
    close(fd);
    let mapped = p > 0 && unsafe { core::slice::from_raw_parts(p as *const u8, 24) } == b"seed file from the host\n";
    check("file-backed mmap", mapped);

    let a = c("/work/a.txt");
    let b = c("/work/b.txt");
    check("rename", sys(38, [AT_FDCWD, a.as_ptr() as u64, AT_FDCWD, b.as_ptr() as u64, 0, 0]) == 0);
    check("old name is gone", open("/work/a.txt", O_RDONLY) == -ENOENT);
    check("unlink", path_op(35, "/work/b.txt", 0) == 0);
    check("rmdir", path_op(35, "/work", 0x200) == 0);

    let dn = open("/dev/null", O_WRONLY);
    check("/dev/null swallows writes", write(dn, b"discarded") == 9);
    let ur = open("/dev/urandom", O_RDONLY);
    let mut rnd = [0u8; 16];
    check("/dev/urandom gives bytes", read(ur, &mut rnd) == 16 && rnd.iter().any(|&b| b != 0));
    let d = sys(23, [1, 0, 0, 0, 0, 0]); // dup(stdout)
    check("dup(stdout)", d >= 3 && write(d, b"    (written through a dup of stdout)\n") > 0);

    let out = open("/out.txt", O_WRONLY | O_CREAT | O_TRUNC);
    check("write /out.txt for the host", write(out, b"written by the guest\n") == 21);
    close(out);

    // ---------------- threads
    let mut stacks = Vec::new();
    for i in 0..THREADS {
        let st = mmap(64 * 1024, 3, 0x22, -1); // RW, MAP_PRIVATE|MAP_ANONYMOUS
        let tid = unsafe { spawn(st as u64 + 64 * 1024, &TIDS[i], worker, i) };
        stacks.push(st);
        check("clone a thread", tid > 1000);
    }
    for t in &TIDS {
        loop {
            let v = t.load(Acquire);
            if v == 0 {
                break;
            }
            futex_wait(t, v);
        }
    }
    let total = unsafe { core::ptr::read_volatile(&raw const COUNTER) };
    println!("    counter = {total}, contended lock acquisitions = {}", CONTENDED.load(Relaxed));
    check("4 threads x 5000 locked increments = 20000", total == THREADS as u64 * PER_THREAD);
    let mut tids: Vec<u32> = SEEN_TIDS.iter().map(|t| t.load(Relaxed)).collect();
    tids.sort();
    tids.dedup();
    check("each thread has its own tid", tids.len() == THREADS && tids[0] > 1000);
    check("threads really interleaved (lock was contended)", CONTENDED.load(Relaxed) > 0);
    check("main thread tid is the pid", sys(178, [0; 6]) == sys(172, [0; 6]));

    // ---------------- processes
    let me = sys(172, [0; 6]);
    check("wait4 with no children gives ECHILD", wait(-1, 0).0 == -10);

    // fork + pipe: the child reports through the pipe and its exit status.
    let (r, w) = pipe(0);
    let child = fork();
    if child == 0 {
        close(r);
        let ppid_ok = sys(173, [0; 6]) == me;
        let own_pid = sys(172, [0; 6]) != me;
        write(w, b"hello from the child");
        exit_now(if ppid_ok && own_pid { 42 } else { 43 });
    }
    check("fork returns the child's pid", child > me);
    close(w);
    let mut got = Vec::new();
    let mut buf = [0u8; 64];
    loop {
        let n = read(r, &mut buf);
        if n <= 0 {
            break;
        }
        got.extend_from_slice(&buf[..n as usize]);
    }
    close(r);
    check("read the child's message until EOF", got == b"hello from the child");
    let (pid, status) = wait(-1, 0);
    check("wait4 reaps the child with exit status 42", pid == child && status == 42 << 8);

    // A transfer bigger than the pipe buffer: both sides must block and resume.
    const BIG: usize = 300_000;
    let (r, w) = pipe(0);
    let child = fork();
    if child == 0 {
        close(r);
        let chunk: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();
        let mut sent = 0;
        while sent < BIG {
            // Writes may be short when the pipe is nearly full: resume mid-chunk.
            let off = sent % chunk.len();
            let n = write(w, &chunk[off..(off + BIG - sent).min(chunk.len())]);
            if n <= 0 {
                exit_now(1);
            }
            sent += n as usize;
        }
        exit_now(0);
    }
    close(w);
    check("WNOHANG on a running child returns 0", wait(child, 1).0 == 0);
    let (mut total, mut sum) = (0usize, 0u64);
    let mut buf = vec![0u8; 7_000];
    loop {
        let n = read(r, &mut buf);
        if n <= 0 {
            break;
        }
        for &b in &buf[..n as usize] {
            sum = sum.wrapping_mul(31).wrapping_add(b as u64);
        }
        total += n as usize;
    }
    close(r);
    let mut want = 0u64;
    for i in 0..BIG {
        want = want.wrapping_mul(31).wrapping_add(((i % 10_000) % 251) as u64);
    }
    check("300 KB through a 64 KB pipe arrives intact", total == BIG && sum == want);
    check("big-transfer child exits 0", wait(child, 0) == (child, 0));

    // Writing to a pipe nobody reads kills the writer with SIGPIPE.
    let (r, w) = pipe(0);
    let child = fork();
    if child == 0 {
        close(r);
        loop {
            write(w, &[0u8; 4096]);
        }
    }
    close(r);
    close(w);
    let (pid, status) = wait(child, 0);
    check("writer to a closed pipe dies of SIGPIPE", pid == child && status == 13);

    // execve: the child becomes a fresh copy of this program, and a
    // close-on-exec descriptor does not survive the exec.
    let child = fork();
    if child == 0 {
        let (_, wfd) = pipe(0o2000000); // O_CLOEXEC
        let mut fd_arg = String::new();
        let _ = core::fmt::write(&mut fd_arg, format_args!("{wfd}"));
        let (path, a1, a2) = (c("/posix"), c("exec-child"), c(&fd_arg));
        let argv = [path.as_ptr() as u64, a1.as_ptr() as u64, a2.as_ptr() as u64, 0];
        let env = c("HF_EXEC=1");
        let envp = [env.as_ptr() as u64, 0];
        sys(221, [path.as_ptr() as u64, argv.as_ptr() as u64, envp.as_ptr() as u64, 0, 0, 0]);
        exit_now(99); // execve failed
    }
    let (pid, status) = wait(child, 0);
    check("execve runs the new program (and closes O_CLOEXEC fds)", pid == child && status == 33 << 8);
    let p = c("/no/such/program");
    let argv = [p.as_ptr() as u64, 0];
    check("execve of a missing file gives ENOENT", sys(221, [p.as_ptr() as u64, argv.as_ptr() as u64, 0, 0, 0, 0]) == -ENOENT);

    // ---------------- signals
    check("install a SIGUSR1 handler", sigaction(SIGUSR1, on_usr1 as *const () as usize, 0) == 0);
    kill(me, SIGUSR1);
    check("kill(self) runs the handler before kill returns", USR1_COUNT.load(Relaxed) == 1);
    sigprocmask(0, bit(SIGUSR1)); // SIG_BLOCK
    kill(me, SIGUSR1);
    let mut pending = 0u64;
    sys(136, [&mut pending as *mut u64 as u64, 8, 0, 0, 0, 0]);
    check("a blocked signal stays pending", USR1_COUNT.load(Relaxed) == 1 && pending & bit(SIGUSR1) != 0);
    sigprocmask(1, bit(SIGUSR1)); // SIG_UNBLOCK
    check("unblocking delivers it", USR1_COUNT.load(Relaxed) == 2);
    check("the mask is restored after the handler", current_mask() & bit(SIGUSR1) == 0);

    let v: u64;
    check("install a SIGSEGV handler", sigaction(SIGSEGV, on_segv as *const () as usize, 0) == 0);
    unsafe { asm!("ldr x0, [{p}]", p = in(reg) 0x8u64, inout("x0") 7u64 => v) };
    check("SIGSEGV handler sees the fault address and resumes", SEGV_ADDR.load(Relaxed) == 0x8 && v == 7);

    // A signal interrupts a blocked read: EINTR without SA_RESTART.
    let (r, w) = pipe(0);
    let child = fork();
    if child == 0 {
        close(r);
        kill(sys(173, [0; 6]), SIGUSR1); // to the parent, blocked in read
        // Keep the pipe open a while, so EOF can't win the race with the signal.
        let ts = [1u64, 0];
        sys(101, [ts.as_ptr() as u64, 0, 0, 0, 0, 0]); // nanosleep(1 s)
        exit_now(0);
    }
    close(w);
    let mut buf = [0u8; 8];
    let n = read(r, &mut buf);
    check("a signal interrupts a blocked read with EINTR", n == -EINTR && USR1_COUNT.load(Relaxed) == 3);
    check("then the read sees EOF", read(r, &mut buf) == 0);
    close(r);
    wait(child, 0);

    // SIGCHLD with SA_RESTART: the handler runs and wait4 resumes by itself.
    sigaction(SIGCHLD, on_chld as *const () as usize, SA_RESTART);
    let child = fork();
    if child == 0 {
        exit_now(5);
    }
    let (pid, status) = wait(child, 0);
    check("SIGCHLD handler runs; SA_RESTART resumes wait4", pid == child && status == 5 << 8 && CHLD_COUNT.load(Relaxed) == 1);

    // sigsuspend: wait with USR1 unblocked, then the old mask comes back.
    sigprocmask(0, bit(SIGUSR1));
    let child = fork();
    if child == 0 {
        kill(sys(173, [0; 6]), SIGUSR1);
        exit_now(0);
    }
    let empty = 0u64;
    let r = sys(133, [&empty as *const u64 as u64, 8, 0, 0, 0, 0]);
    check("sigsuspend returns EINTR after the handler", r == -EINTR && USR1_COUNT.load(Relaxed) == 4);
    check("sigsuspend restores the blocked mask", current_mask() & bit(SIGUSR1) != 0);
    sigprocmask(1, bit(SIGUSR1));
    wait(child, 0);

    // An alternate signal stack.
    let alt = mmap(64 * 1024, 3, 0x22, -1) as u64;
    let ss = [alt, 0, 64 * 1024];
    check("sigaltstack", sys(132, [ss.as_ptr() as u64, 0, 0, 0, 0, 0]) == 0);
    sigaction(SIGUSR1, on_usr1 as *const () as usize, SA_ONSTACK);
    kill(me, SIGUSR1);
    let sp = USR1_SP.load(Relaxed);
    check("SA_ONSTACK handler runs on the alternate stack", sp > alt && sp < alt + 64 * 1024);

    // ---------------- poll and select
    let (r, w) = pipe(0);
    let mut fds = [pollfd(r, 1)]; // POLLIN
    check("ppoll on an empty pipe with zero timeout returns 0", ppoll(&mut fds, Some(0)) == 0 && fds[0][3] == 0);
    write(w, b"x");
    check("ppoll sees data (POLLIN)", ppoll(&mut fds, None) == 1 && fds[0][3] == 1);
    let mut buf = [0u8; 1];
    read(r, &mut buf);
    check("a timed ppoll with nothing to wake it times out", ppoll(&mut fds, Some(10_000_000)) == 0);
    let child = fork();
    if child == 0 {
        write(w, b"late");
        exit_now(0);
    }
    check("ppoll blocks until another process writes", ppoll(&mut fds, None) == 1 && fds[0][3] == 1);
    wait(child, 0);
    let mut set = [1u64 << r];
    let ts = [1u64, 0];
    let n = sys(72, [r as u64 + 1, set.as_mut_ptr() as u64, 0, 0, ts.as_ptr() as u64, 0]);
    check("pselect6 reports the readable pipe", n == 1 && set[0] == 1 << r);
    close(w);
    let mut buf = [0u8; 8];
    read(r, &mut buf);
    let mut fds = [pollfd(r, 1)];
    check("ppoll reports POLLHUP once writers are gone", ppoll(&mut fds, None) == 1 && fds[0][3] & 16 != 0);
    close(r);
    let mut bad = [pollfd(77, 1)];
    check("ppoll flags a bad fd with POLLNVAL", ppoll(&mut bad, Some(0)) == 1 && bad[0][3] == 32);

    // ---------------- virtual time
    let t0 = now_ns();
    check("nanosleep(2 s) returns 0", sleep_ns(2_000_000_000) == 0);
    let slept = now_ns() - t0;
    check("the clock moved 2 s (virtual, so no real waiting)", (2_000 * MS..2_001 * MS).contains(&slept));
    let mut rt = [0u64; 2];
    sys(113, [0, rt.as_mut_ptr() as u64, 0, 0, 0, 0]);
    check("CLOCK_REALTIME is a plausible date (after 2020)", rt[0] > 1_577_836_800);

    // ---------------- eventfd
    let efd = sys(19, [0, 0o4000, 0, 0, 0, 0]); // EFD_NONBLOCK
    check("eventfd: empty read gives EAGAIN", read_u64(efd) == -EAGAIN);
    write_u64(efd, 3);
    write_u64(efd, 4);
    check("eventfd sums writes (3 + 4 = 7)", read_u64(efd) == 7);
    let sem = sys(19, [3, 1 | 0o4000, 0, 0, 0, 0]); // EFD_SEMAPHORE
    let reads = [read_u64(sem), read_u64(sem), read_u64(sem), read_u64(sem)];
    check("semaphore eventfd counts down one at a time", reads == [1, 1, 1, -EAGAIN]);
    close(sem);

    // ---------------- timerfd
    let tfd = sys(85, [1, 0, 0, 0, 0, 0]); // CLOCK_MONOTONIC
    let t0 = now_ns();
    timerfd_arm(tfd, 50 * MS, 10 * MS);
    check("timerfd: first blocking read gives 1 expiration", read_u64(tfd) == 1);
    check("... after 50 ms of virtual time", (50 * MS..51 * MS).contains(&(now_ns() - t0)));
    sleep_ns(35 * MS);
    check("periodic timer: 35 ms later, 3 more expirations", read_u64(tfd) == 3);
    timerfd_arm(tfd, 0, 0); // disarm

    // ---------------- epoll
    let ep = sys(20, [0o2000000, 0, 0, 0, 0, 0]); // EPOLL_CLOEXEC
    let (sa, sb) = socketpair(1);
    check("epoll_ctl ADD", epoll_add(ep, sa, 1, 42) == 0);
    check("epoll_ctl rejects a regular file (EPERM)", epoll_add(ep, open("/input.txt", O_RDONLY), 1, 0) == -1);
    check("epoll: nothing ready with timeout 0", epoll_wait(ep, 0).0 == 0);
    write(sb, b"ping");
    let (n, evs) = epoll_wait(ep, -1);
    check("epoll reports the readable socket with its data", n == 1 && evs[0] == (1, 42));
    check("level-triggered: still reported while unread", epoll_wait(ep, 0).0 == 1);
    let mut buf = [0u8; 16];
    check("socketpair carries the bytes", read(sa, &mut buf) == 4 && &buf[..4] == b"ping");
    let et = sys(19, [0, 0o4000, 0, 0, 0, 0]);
    epoll_add(ep, et, 1 | (1 << 31), 7); // EPOLLIN | EPOLLET
    write_u64(et, 1);
    let first = epoll_wait(ep, 0);
    let again = epoll_wait(ep, 0);
    write_u64(et, 1);
    let after_write = epoll_wait(ep, 0);
    check("edge-triggered: reported once per change", first.1 == [(1, 7)] && again.0 == 0 && after_write.1 == [(1, 7)]);
    // A timer inside epoll: the wait sleeps (virtually) until it fires.
    epoll_add(ep, tfd, 1, 99);
    let t0 = now_ns();
    timerfd_arm(tfd, 30 * MS, 0);
    let (n, evs) = epoll_wait(ep, -1);
    check("epoll_wait sleeps until a timerfd fires", n == 1 && evs[0].1 == 99 && (30 * MS..31 * MS).contains(&(now_ns() - t0)));
    read_u64(tfd);
    check("epoll_wait with a timeout times out", epoll_wait(ep, 25).0 == 0);
    // Another process makes the socket readable.
    let child = fork();
    if child == 0 {
        sleep_ns(5 * MS);
        write(sb, b"late");
        exit_now(0);
    }
    let (n, evs) = epoll_wait(ep, -1);
    check("epoll wakes when another process writes", n == 1 && evs[0] == (1, 42));
    read(sa, &mut buf);
    wait(child, 0);
    close(ep);

    // ---------------- sockets
    let (pa, pb) = socketpair(5); // SOCK_SEQPACKET
    write(pa, b"ab");
    write(pa, b"cde");
    let (n1, n2) = (read(pb, &mut buf), read(pb, &mut buf));
    check("seqpacket keeps message boundaries", n1 == 2 && n2 == 3);
    check("shutdown(SHUT_WR) gives the peer EOF", sys(210, [pa as u64, 1, 0, 0, 0, 0]) == 0 && read(pb, &mut buf) == 0);
    close(pa);
    close(pb);
    close(sb);
    check("MSG_NOSIGNAL: EPIPE instead of SIGPIPE", sys(206, [sa as u64, b"x".as_ptr() as u64, 1, 0x4000, 0, 0]) == -32);
    close(sa);
    check("connect to a name nobody listens on: ECONNREFUSED", connect_to("@hf-nobody") == -111);

    let srv = sys(198, [1, 1 | 0o2000000, 0, 0, 0, 0]); // SOCK_STREAM | SOCK_CLOEXEC
    let (addr, len) = sockaddr("@hf-test");
    check("bind an abstract name", sys(200, [srv as u64, addr.as_ptr() as u64, len, 0, 0, 0]) == 0);
    check("listen", sys(201, [srv as u64, 8, 0, 0, 0, 0]) == 0);
    let child = fork();
    if child == 0 {
        let s = connect_to("@hf-test");
        if s < 0 {
            exit_now(1);
        }
        write(s, b"hello server");
        let mut reply = [0u8; 8];
        let n = read(s, &mut reply);
        exit_now(if n == 2 && &reply[..2] == b"hi" { 0 } else { 2 });
    }
    let mut peer = [0u8; 110];
    let mut plen = 110u32;
    let c = sys(242, [srv as u64, peer.as_mut_ptr() as u64, &mut plen as *mut u32 as u64, 0, 0, 0]); // accept4 (blocks)
    check("accept blocks until a client connects", c >= 0);
    let n = read(c, &mut buf);
    check("server receives the client's message", n == 12 && &buf[..12] == b"hello server");
    write(c, b"hi");
    check("client got the reply (exit 0)", wait(child, 0) == (child, 0));
    let mut name = [0u8; 110];
    let mut nlen = 110u32;
    sys(204, [srv as u64, name.as_mut_ptr() as u64, &mut nlen as *mut u32 as u64, 0, 0, 0]);
    check("getsockname returns the abstract name", nlen == 10 && &name[2..10] == b"\0hf-test");
    close(c);
    close(srv);

    // ---------------- passing descriptors (SCM_RIGHTS)
    let (sa, sb) = socketpair(1);
    let child = fork();
    if child == 0 {
        // Make a pipe, hand its read end to the parent, then write into it.
        let (r, w) = pipe(0);
        if send_fds(sb, b"p", &[r as i32]) != 1 {
            exit_now(1);
        }
        close(r);
        write(w, b"through a passed pipe");
        exit_now(0); // closes the write end: the parent sees EOF
    }
    let mut buf = [0u8; 64];
    let (n, fds, _) = recv_fds(sa, &mut buf, 1, 0x4000_0000); // MSG_CMSG_CLOEXEC
    check("recvmsg receives a descriptor from another process", n == 1 && buf[0] == b'p' && fds.len() == 1);
    let got = fds[0] as i64;
    check("MSG_CMSG_CLOEXEC marks it close-on-exec", sys(25, [got as u64, 1, 0, 0, 0, 0]) == 1); // F_GETFD
    wait(child, 0);
    let n = read(got, &mut buf);
    check("reading the passed pipe gets the child's data", n == 21 && &buf[..21] == b"through a passed pipe");
    check("... then EOF (the child's write end is gone)", read(got, &mut buf) == 0);
    close(got);

    let file = open("/input.txt", O_RDONLY);
    send_fds(sb, b"f", &[file as i32]);
    close(file);
    let (_, fds, _) = recv_fds(sa, &mut buf, 1, 0);
    let n = read(fds[0] as i64, &mut buf);
    check("a passed file stays open after the sender closes it", n > 0 && buf[..n as usize].starts_with(b"seed file"));
    close(fds[0] as i64);

    write(sb, b"aa");
    send_fds(sb, b"bb", &[0]);
    let (n1, f1, _) = recv_fds(sa, &mut buf, 1, 0);
    let (n2, f2, _) = recv_fds(sa, &mut buf, 1, 0);
    check("a stream read stops where descriptors were attached", n1 == 2 && f1.is_empty() && n2 == 2 && f2.len() == 1);
    close(f2[0] as i64);

    send_fds(sb, b"2", &[0, 1]);
    let (n, fds, flags) = recv_fds(sa, &mut buf, 1, 0);
    check("too little control room: one fd kept, MSG_CTRUNC set", n == 1 && fds.len() == 1 && flags & 8 != 0);
    close(fds[0] as i64);

    send_fds(sb, b"z", &[0]);
    check("a plain read() takes the data and drops the descriptors", read(sa, &mut buf) == 1);

    write(sb, b"peek");
    let p = sys(207, [sa as u64, buf.as_mut_ptr() as u64, 64, 2, 0, 0]); // recvfrom MSG_PEEK
    let mut avail = 0i32;
    sys(29, [sa as u64, 0x541b, &mut avail as *mut i32 as u64, 0, 0, 0]); // ioctl FIONREAD
    check("MSG_PEEK leaves the data queued (FIONREAD = 4)", p == 4 && &buf[..4] == b"peek" && avail == 4);
    check("... and the next read still gets it", read(sa, &mut buf) == 4 && &buf[..4] == b"peek");
    close(sa);
    close(sb);

    // ---------------- shared memory
    let page = mmap(4096, PROT_RW, MAP_SHARED | MAP_ANON, -1);
    let flag = at32(page);
    let data = at32(page + 4);
    let child = fork();
    if child == 0 {
        sleep_ns(5 * MS);
        data.store(1234, Relaxed);
        flag.store(1, Relaxed);
        shared_wake(flag);
        // Wait for the parent's answer in the same page.
        while flag.load(Relaxed) != 2 {
            shared_wait(flag, 1);
        }
        exit_now(if data.load(Relaxed) == 5678 { 0 } else { 1 });
    }
    while flag.load(Relaxed) == 0 {
        shared_wait(flag, 0); // woken by the child, from another process
    }
    check("MAP_SHARED|MAP_ANONYMOUS: the parent sees the child's write", data.load(Relaxed) == 1234);
    data.store(5678, Relaxed);
    flag.store(2, Relaxed);
    shared_wake(flag);
    check("... and the child sees the parent's (futex across processes)", wait(child, 0) == (child, 0));

    // Two processes hammer one counter; they are switched many times
    // mid-loop, so atomics must hold up across process switches.
    let counter = unsafe { &*((page + 8) as *const AtomicU64) };
    const N: u64 = 50_000;
    let child = fork();
    if child == 0 {
        for _ in 0..N {
            counter.fetch_add(1, Relaxed);
        }
        exit_now(0);
    }
    for _ in 0..N {
        counter.fetch_add(1, Relaxed);
    }
    wait(child, 0);
    check("two processes add 50,000 each to a shared counter: 100,000", counter.load(Relaxed) == 2 * N);

    let m = memfd("hf-test", 2); // MFD_ALLOW_SEALING
    check("memfd_create", m >= 0);
    check("write to a memfd", write(m, b"hello shared") == 12);
    check("ftruncate grows it (fstat size 8192)", sys(46, [m as u64, 8192, 0, 0, 0, 0]) == 0 && file_size(m) == 8192);
    let view = mmap(8192, PROT_RW, MAP_SHARED, m);
    let bytes = unsafe { core::slice::from_raw_parts_mut(view as *mut u8, 8192) };
    check("mmap(MAP_SHARED) shows the memfd's contents", &bytes[..12] == b"hello shared");
    bytes[6..12].copy_from_slice(b"WORLD!");
    let mut buf = [0u8; 16];
    check("a store through the mapping is visible to pread", pread(m, &mut buf[..12], 0) == 12 && &buf[..12] == b"hello WORLD!");
    let snap = mmap(4096, PROT_RW, MAP_PRIVATE, m);
    unsafe { *(snap as *mut u8) = b'J' };
    check("MAP_PRIVATE is a private copy", pread(m, &mut buf[..1], 0) == 1 && buf[0] == b'h' && bytes[0] == b'h');

    // Hand the memfd to a child over a socket; it maps it and writes.
    let (sa, sb) = socketpair(1);
    let child = fork();
    if child == 0 {
        close(m);
        let (_, fds, _) = recv_fds(sb, &mut buf, 1, 0);
        let v = mmap(8192, PROT_RW, MAP_SHARED, fds[0] as i64);
        let s = unsafe { core::slice::from_raw_parts_mut(v as *mut u8, 8192) };
        s[4096..4100].copy_from_slice(b"kid!");
        exit_now(0);
    }
    send_fds(sa, b"m", &[m as i32]);
    wait(child, 0);
    check("a child that received the memfd writes into our mapping", &bytes[4096..4100] == b"kid!");
    close(sa);
    close(sb);

    check("F_ADD_SEALS(write, grow, shrink)", sys(25, [m as u64, 1033, 8 | 4 | 2, 0, 0, 0]) == 0);
    check("F_GET_SEALS", sys(25, [m as u64, 1034, 0, 0, 0, 0]) == 14);
    check("a sealed memfd refuses writes and resizing", write(m, b"x") == -EPERM && sys(46, [m as u64, 100, 0, 0, 0, 0]) == -EPERM);
    let plain = memfd("plain", 1); // MFD_CLOEXEC, no sealing
    check("without MFD_ALLOW_SEALING, seals can't be added", sys(25, [plain as u64, 1033, 8, 0, 0, 0]) == -EPERM);
    close(plain);
    close(m);

    // Android's ashmem.
    let ash = open("/dev/ashmem", O_RDWR);
    let name = b"hf-region\0";
    sys(29, [ash as u64, 0x4100_7701, name.as_ptr() as u64, 0, 0, 0]); // ASHMEM_SET_NAME
    sys(29, [ash as u64, 0x4008_7703, 4096, 0, 0, 0]); // ASHMEM_SET_SIZE
    check("ashmem: SET_SIZE then GET_SIZE", sys(29, [ash as u64, 0x7704, 0, 0, 0, 0]) == 4096);
    let mut got = [0u8; 256];
    sys(29, [ash as u64, 0x8100_7702, got.as_mut_ptr() as u64, 0, 0, 0]); // ASHMEM_GET_NAME
    check("ashmem: GET_NAME", got.starts_with(b"hf-region\0"));
    let reg = mmap(4096, PROT_RW, MAP_SHARED, ash);
    let child = fork();
    if child == 0 {
        at32(reg).store(0xA5A5, Relaxed);
        exit_now(0);
    }
    wait(child, 0);
    check("ashmem region shared with a child", at32(reg).load(Relaxed) == 0xA5A5);
    check("mapping more than the ashmem size fails", mmap(8192, PROT_RW, MAP_SHARED, ash) < 0);
    close(ash);

    // ---------------- setitimer / SIGALRM
    static ALRM: AtomicU64 = AtomicU64::new(0);
    extern "C" fn on_alrm(_s: i32, _i: *const u8, _u: *mut u8) {
        ALRM.fetch_add(1, Relaxed);
    }
    sigaction(14, on_alrm as *const () as usize, 0);
    let t0 = now_ns();
    let itv = [0u64, 0, 0, 20_000]; // it_interval = 0, it_value = 20 ms (timevals)
    sys(103, [0, itv.as_ptr() as u64, 0, 0, 0, 0]);
    let empty = 0u64;
    sys(133, [&empty as *const u64 as u64, 8, 0, 0, 0, 0]); // sigsuspend
    check("setitimer delivers SIGALRM after 20 ms", ALRM.load(Relaxed) == 1 && (20 * MS..21 * MS).contains(&(now_ns() - t0)));

    let _ = vec![0u8; 1]; // keep alloc linked
    println!("{failures} checks failed");
    failures
}
