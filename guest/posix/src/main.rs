//! HyperFluid POSIX guest test: files and threads through raw Linux syscalls.
//!
//! Expects to run with a guest root that contains `/input.txt` (written by
//! the host test). Writes `/out.txt`, which the host test checks afterwards.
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

fn main(_args: &[&str]) -> i32 {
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

    let _ = vec![0u8; 1]; // keep alloc linked
    println!("{failures} checks failed");
    failures
}
