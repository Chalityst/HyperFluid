//! Minimal freestanding Linux/AArch64 runtime shared by the guest programs:
//! `_start`, syscalls, a brk-based heap, `println!` and a panic handler.
//! The including crate provides `fn main(args: &[&str]) -> i32`.

#![allow(dead_code)]

use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::arch::{asm, naked_asm};
use core::sync::atomic::{AtomicU64, Ordering};

pub unsafe fn syscall3(n: u64, a: u64, b: u64, c: u64) -> i64 {
    let r: i64;
    asm!("svc 0", in("x8") n, inlateout("x0") a => r, in("x1") b, in("x2") c, options(nostack));
    r
}

pub unsafe fn syscall6(n: u64, a: u64, b: u64, c: u64, d: u64, e: u64, f: u64) -> i64 {
    let r: i64;
    asm!("svc 0", in("x8") n, inlateout("x0") a => r, in("x1") b, in("x2") c, in("x3") d, in("x4") e, in("x5") f, options(nostack));
    r
}

/// Exit only the calling thread (Linux `exit`, not `exit_group`).
pub fn thread_exit(code: i32) -> ! {
    unsafe { asm!("svc 0", in("x8") 93u64, in("x0") code as u64, options(noreturn, nostack)) }
}

pub fn write(fd: u64, buf: &[u8]) {
    unsafe { syscall3(64, fd, buf.as_ptr() as u64, buf.len() as u64) };
}

pub fn exit(code: i32) -> ! {
    unsafe { asm!("svc 0", in("x8") 94u64, in("x0") code as u64, options(noreturn, nostack)) }
}

fn brk(addr: u64) -> u64 {
    unsafe { syscall3(214, addr, 0, 0) as u64 }
}

pub struct Out;
impl core::fmt::Write for Out {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        write(1, s.as_bytes());
        Ok(())
    }
}

#[macro_export]
macro_rules! println {
    ($($t:tt)*) => {{ use core::fmt::Write as _; let _ = writeln!($crate::rt::Out, $($t)*); }};
}

struct BrkAlloc;
static HEAP_END: AtomicU64 = AtomicU64::new(0);
static HEAP_NEXT: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for BrkAlloc {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if HEAP_END.load(Ordering::Relaxed) == 0 {
            let b = brk(0);
            HEAP_NEXT.store(b, Ordering::Relaxed);
            HEAP_END.store(b, Ordering::Relaxed);
        }
        let start = (HEAP_NEXT.load(Ordering::Relaxed) + l.align() as u64 - 1) & !(l.align() as u64 - 1);
        let end = start + l.size() as u64;
        if end > HEAP_END.load(Ordering::Relaxed) {
            let want = (end + 0xffff) & !0xffff;
            if brk(want) != want {
                return core::ptr::null_mut();
            }
            HEAP_END.store(want, Ordering::Relaxed);
        }
        HEAP_NEXT.store(end, Ordering::Relaxed);
        start as *mut u8
    }
    unsafe fn dealloc(&self, _: *mut u8, _: Layout) {}
}

#[global_allocator]
static ALLOC: BrkAlloc = BrkAlloc;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    crate::println!("PANIC: {info}");
    exit(101)
}

#[unsafe(naked)]
#[no_mangle]
pub extern "C" fn _start() -> ! {
    naked_asm!("mov x0, sp", "bl {main}", main = sym start_main)
}

unsafe extern "C" fn start_main(sp: *const u64) -> ! {
    let argc = *sp as usize;
    let argv = sp.add(1) as *const *const u8;
    let mut args = Vec::new();
    for i in 0..argc {
        let p = *argv.add(i);
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        args.push(core::str::from_utf8(core::slice::from_raw_parts(p, n)).unwrap_or("?"));
    }
    exit(crate::main(&args))
}
