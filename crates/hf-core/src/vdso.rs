//! The vDSO for x86-64 guests: `clock_gettime`, `gettimeofday`, `time`
//! and `getcpu` answered inside the guest.
//!
//! Programs read the clock all the time (over a quarter of all system calls
//! in an Android boot), and each call would leave the virtual machine. As on
//! Linux, every process instead maps two pages the kernel provides: one of
//! data, and a tiny ELF library whose function reads them and the
//! processor's time stamp counter. The C library finds it through
//! `AT_SYSINFO_EHDR`.
//!
//! The guest's clock only runs while the guest does, so the data page is
//! rewritten on every entry: the time now, and the counter's value now. The
//! time at the next exit is computed from the same counter, so the two
//! always agree. A thread stopped in the middle and resumed after another
//! entry sees the sequence number change and starts over.

use crate::memory::{Shm, ShmRef};
use std::cell::{Cell, RefCell};

const PAGE: usize = 4096;
/// Data page, then code page.
pub const SIZE: u64 = 2 * PAGE as u64;

// Words of the data page.
const SEQ: usize = 0;
const TSC0: usize = 1;
const MULT: usize = 2;
const BASE: usize = 3;
const WALL: usize = 4;
/// How far each processor's counter is ahead of the first one's.
const AHEAD: usize = 8;
const PROCESSORS: u8 = 8;

struct Shared {
    obj: ShmRef,
    data: *mut u64,
}

thread_local! {
    static SHARED: RefCell<Option<Shared>> = const { RefCell::new(None) };
    /// The guest's monotonic time, and the wall clock's offset from it.
    static AHEADS: RefCell<[u64; PROCESSORS as usize]> = const { RefCell::new([0; PROCESSORS as usize]) };
    static NOW: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
}

/// The pages to map (one object for every process of the guest).
pub fn object() -> ShmRef {
    SHARED.with(|s| {
        s.borrow_mut()
            .get_or_insert_with(|| {
                let obj = Shm::new(0, "[vdso]");
                obj.borrow_mut().write_at(0, &[0; PAGE]);
                obj.borrow_mut().write_at(PAGE, &image());
                obj.borrow_mut().set_len(SIZE as usize);
                let data = obj.borrow().host_page(0).expect("just written") as *mut u64;
                Shared { obj, data }
            })
            .obj
            .clone()
    })
}

/// Are there pages that don't tell the clock yet?
pub fn unset() -> bool {
    // SAFETY: as in `enter`.
    SHARED.with(|s| s.borrow().as_ref().is_some_and(|s| unsafe { *s.data.add(MULT) == 0 }))
}

/// The guest's clock before it runs.
pub fn set_now(mono: u64, wall_base: u64) {
    NOW.with(|n| n.set((mono, wall_base)));
}

/// Processor `i`'s counter is `ahead` of the first one's.
pub fn processor(i: usize, ahead: u64) {
    AHEADS.with(|a| a.borrow_mut()[i] = ahead);
}

/// The guest is about to run; its counter reads `tsc0` now, and one tick
/// is `mult` / 2^32 ns.
pub fn enter(tsc0: u64, mult: u64) {
    SHARED.with(|s| {
        if let Some(s) = &*s.borrow() {
            let (mono, wall) = NOW.with(|n| n.get());
            // SAFETY: the page lives as long as `obj`, and the guest (the
            // only other reader) runs on this thread.
            unsafe {
                *s.data.add(TSC0) = tsc0;
                *s.data.add(MULT) = mult;
                *s.data.add(BASE) = mono;
                *s.data.add(WALL) = wall;
                AHEADS.with(|a| std::ptr::copy_nonoverlapping(a.borrow().as_ptr(), s.data.add(AHEAD), PROCESSORS as usize));
                let q = s.data.add(SEQ);
                q.write_volatile(q.read_volatile().wrapping_add(1));
            }
        }
    })
}

/// `clock_gettime(clk, ts)` in machine code, to run at page offset `at`.
fn clock_gettime(at: usize) -> Vec<u8> {
    let mut c: Vec<u8> = Vec::new();
    // An instruction ending in a RIP-relative reference to a data word.
    let data = |c: &mut Vec<u8>, op: &[u8], word: usize| {
        c.extend(op);
        let next = PAGE + at + c.len() + 4;
        c.extend(((word * 8) as i32 - next as i32).to_le_bytes());
    };
    c.extend([0x83, 0xff, 0x07]); // cmp edi, 7
    c.extend([0x77, 0]); // ja fallback
    let ja = c.len();
    c.extend([0xb8, 0xd3, 0, 0, 0]); // mov eax, 0xd3: REALTIME, MONOTONIC, _RAW, _COARSE, BOOTTIME
    c.extend([0x0f, 0xa3, 0xf8]); // bt eax, edi
    c.extend([0x73, 0]); // jnc fallback
    let jnc = c.len();
    let retry = c.len();
    data(&mut c, &[0x4c, 0x8b, 0x05], SEQ); // mov r8, [seq]
    c.extend([0x0f, 0xae, 0xe8]); // lfence
    c.extend([0x0f, 0x01, 0xf9]); // rdtscp (ecx: which processor)
    c.extend([0x48, 0xc1, 0xe2, 0x20]); // shl rdx, 32
    c.extend([0x48, 0x09, 0xd0]); // or rax, rdx
    c.extend([0x83, 0xe1, PROCESSORS - 1]); // and ecx, 7
    data(&mut c, &[0x4c, 0x8d, 0x15], AHEAD); // lea r10, [ahead]
    c.extend([0x49, 0x2b, 0x04, 0xca]); // sub rax, [r10 + rcx * 8]
    data(&mut c, &[0x48, 0x2b, 0x05], TSC0); // sub rax, [tsc0]
    c.extend([0x73, 0x02]); // jnc +2
    c.extend([0x31, 0xc0]); // xor eax, eax
    data(&mut c, &[0x48, 0xf7, 0x25], MULT); // mul qword [mult]
    c.extend([0x48, 0x0f, 0xac, 0xd0, 0x20]); // shrd rax, rdx, 32
    data(&mut c, &[0x48, 0x03, 0x05], BASE); // add rax, [base]
    data(&mut c, &[0x4c, 0x8b, 0x0d], WALL); // mov r9, [wall]
    data(&mut c, &[0x4c, 0x3b, 0x05], SEQ); // cmp r8, [seq]
    let back = retry as i32 - (c.len() as i32 + 2);
    c.extend([0x75, back as i8 as u8]); // jne retry
    c.extend([0x85, 0xff]); // test edi, edi
    c.extend([0x75, 0x03]); // jnz +3
    c.extend([0x4c, 0x01, 0xc8]); // add rax, r9
    c.extend([0x31, 0xd2]); // xor edx, edx
    c.extend([0xb9, 0x00, 0xca, 0x9a, 0x3b]); // mov ecx, 1000000000
    c.extend([0x48, 0xf7, 0xf1]); // div rcx
    c.extend([0x48, 0x89, 0x06]); // mov [rsi], rax
    c.extend([0x48, 0x89, 0x56, 0x08]); // mov [rsi + 8], rdx
    c.extend([0x31, 0xc0]); // xor eax, eax
    c.push(0xc3); // ret
    let fallback = c.len();
    c.extend([0xb8, 0xe4, 0, 0, 0]); // mov eax, 228
    c.extend([0x0f, 0x05]); // syscall
    c.push(0xc3); // ret
    c[ja - 1] = (fallback - ja) as u8;
    c[jnc - 1] = (fallback - jnc) as u8;
    c
}

/// `call clock_gettime(CLOCK_REALTIME, [rsp])`, the code starting at 0;
/// leaves seconds in rax and nanoseconds in rcx, and rdi as it was.
fn realtime(c: &mut Vec<u8>) {
    c.extend([0x57]); // push rdi
    c.extend([0x48, 0x83, 0xec, 0x10]); // sub rsp, 16
    c.extend([0x48, 0x89, 0xe6]); // mov rsi, rsp
    c.extend([0x31, 0xff]); // xor edi, edi
    c.push(0xe8); // call clock_gettime
    c.extend((-(c.len() as i32 + 4)).to_le_bytes());
    c.extend([0x48, 0x8b, 0x04, 0x24]); // mov rax, [rsp]
    c.extend([0x48, 0x8b, 0x4c, 0x24, 0x08]); // mov rcx, [rsp + 8]
    c.extend([0x48, 0x83, 0xc4, 0x10]); // add rsp, 16
    c.push(0x5f); // pop rdi
}

/// `gettimeofday(tv, tz)`, appended to `c`.
fn gettimeofday(c: &mut Vec<u8>) {
    c.extend([0x48, 0x85, 0xf6]); // test rsi, rsi
    c.extend([0x74, 0x07]); // jz +7
    c.extend([0x48, 0xc7, 0x06, 0, 0, 0, 0]); // mov qword [rsi], 0: no time zone
    c.extend([0x48, 0x85, 0xff]); // test rdi, rdi
    c.extend([0x74, 0]); // jz done
    let jz = c.len();
    realtime(c);
    c.extend([0x48, 0x89, 0x07]); // mov [rdi], rax
    c.extend([0x48, 0x89, 0xc8]); // mov rax, rcx
    c.extend([0x31, 0xd2]); // xor edx, edx
    c.extend([0xb9, 0xe8, 0x03, 0, 0]); // mov ecx, 1000
    c.extend([0x48, 0xf7, 0xf1]); // div rcx
    c.extend([0x48, 0x89, 0x47, 0x08]); // mov [rdi + 8], rax
    c[jz - 1] = (c.len() - jz) as u8;
    c.extend([0x31, 0xc0]); // xor eax, eax
    c.push(0xc3); // ret
}

/// `time(t)`, appended to `c`.
fn time(c: &mut Vec<u8>) {
    realtime(c);
    c.extend([0x48, 0x85, 0xff]); // test rdi, rdi
    c.extend([0x74, 0x03]); // jz +3
    c.extend([0x48, 0x89, 0x07]); // mov [rdi], rax
    c.push(0xc3); // ret
}

/// `getcpu(cpu, node, cache)`: one processor, one node.
fn getcpu(c: &mut Vec<u8>) {
    c.extend([0x48, 0x85, 0xff]); // test rdi, rdi
    c.extend([0x74, 0x06]); // jz +6
    c.extend([0xc7, 0x07, 0, 0, 0, 0]); // mov dword [rdi], 0
    c.extend([0x48, 0x85, 0xf6]); // test rsi, rsi
    c.extend([0x74, 0x06]); // jz +6
    c.extend([0xc7, 0x06, 0, 0, 0, 0]); // mov dword [rsi], 0
    c.extend([0x31, 0xc0]); // xor eax, eax
    c.push(0xc3); // ret
}

/// The exported functions, in symbol order.
const FUNCS: [&str; 4] = ["__vdso_clock_gettime", "__vdso_gettimeofday", "__vdso_time", "__vdso_getcpu"];

/// The ELF image: one loadable segment with a symbol table and the code.
pub fn image() -> Vec<u8> {
    const SYMS: u64 = 0x100; // 1 + 4 symbols
    const HASH: u64 = 0x180;
    const STR: u64 = 0x1a0;
    const DYN: u64 = 0x200;
    const SHDR: u64 = 0x280;
    const CODE: u64 = 0x380;
    let mut code = clock_gettime(CODE as usize);
    let mut starts = vec![0];
    for f in [gettimeofday, time, getcpu] {
        starts.push(code.len());
        f(&mut code);
    }
    starts.push(code.len());
    let mut names = vec![0u8];
    let mut name_at = Vec::new();
    for n in FUNCS {
        name_at.push(names.len() as u32);
        names.extend(n.as_bytes());
        names.push(0);
    }
    names.extend(b"linux-vdso.so.1\0");
    assert!(names.len() as u64 <= DYN - STR);
    let total = CODE + code.len() as u64;
    let mut b = vec![0u8; total as usize];
    let mut put = |at: u64, bytes: &[u8]| b[at as usize..at as usize + bytes.len()].copy_from_slice(bytes);
    let w = |v: &[u64]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
    let pair = |lo: u32, hi: u32| lo as u64 | (hi as u64) << 32;
    let n = FUNCS.len() as u64 + 1;
    put(0, &[0x7f, b'E', b'L', b'F', 2, 1, 1]);
    put(16, &w(&[pair(3 | 62 << 16, 1), 0, 64, SHDR])); // ET_DYN, x86-64
    put(52, &[64, 0, 56, 0, 2, 0, 64, 0, 3, 0, 2, 0]); // sizes and counts
    put(64, &w(&[pair(1, 5), 0, 0, 0, total, total, 4096])); // PT_LOAD, R X
    put(120, &w(&[pair(2, 4), DYN, DYN, DYN, 7 * 16, 7 * 16, 8])); // PT_DYNAMIC
    for i in 0..FUNCS.len() {
        let (at, len) = (CODE + starts[i] as u64, (starts[i + 1] - starts[i]) as u64);
        put(SYMS + 24 * (i as u64 + 1), &w(&[pair(name_at[i], 0x12 | 1 << 16), at, len])); // a global function
    }
    // One bucket holding symbol 1, chained through the rest.
    let mut hash = vec![1u32, n as u32, 1, 0];
    hash.extend((2..n as u32).chain([0]));
    put(HASH, &hash.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>());
    put(STR, &names);
    put(DYN, &w(&[4, HASH, 5, STR, 6, SYMS, 10, names.len() as u64, 11, 24, 14, name_at[3] as u64 + FUNCS[3].len() as u64 + 1, 0, 0]));
    put(SHDR + 64, &w(&[pair(0, 11), 2, SYMS, SYMS, 24 * n, pair(2, 1), 8, 24])); // .dynsym
    put(SHDR + 128, &w(&[pair(0, 3), 2, STR, STR, names.len() as u64, 0, 1, 0])); // .dynstr
    put(CODE, &code);
    b
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;

    /// The address of an exported function, found as the C library does.
    fn sym(elf: &[u8], name: &str) -> u64 {
        let word = |at: usize| u64::from_le_bytes(elf[at..at + 8].try_into().unwrap());
        let (syms, strs, count) = (0x100, 0x1a0, u32::from_le_bytes(elf[0x184..0x188].try_into().unwrap()) as usize);
        (1..count)
            .find(|i| {
                let n = u32::from_le_bytes(elf[syms + 24 * i..syms + 24 * i + 4].try_into().unwrap()) as usize;
                elf[strs + n..].split(|&b| b == 0).next() == Some(name.as_bytes())
            })
            .map(|i| word(0x100 + 24 * i + 8))
            .expect(name)
    }

    #[test]
    fn exports_what_bionic_looks_up() {
        let elf = image();
        assert!(elf.len() <= PAGE);
        let mut at: Vec<u64> = FUNCS.iter().map(|f| sym(&elf, f)).collect();
        at.dedup();
        assert_eq!(at.len(), 4);
    }

    /// Run the guest's code on the host, on a counter value in the past.
    #[test]
    #[cfg(windows)]
    fn reads_the_clock() {
        unsafe extern "system" {
            fn VirtualAlloc(addr: *mut std::ffi::c_void, size: usize, kind: u32, prot: u32) -> *mut std::ffi::c_void;
        }
        // PAGE_EXECUTE_READWRITE
        let p = unsafe { VirtualAlloc(std::ptr::null_mut(), SIZE as usize, 0x3000, 0x40) } as *mut u8;
        let elf = image();
        assert!(elf.len() <= PAGE);
        unsafe { std::ptr::copy_nonoverlapping(elf.as_ptr(), p.add(PAGE), elf.len()) };
        let at = sym(&elf, "__vdso_clock_gettime");
        let f: extern "sysv64" fn(u32, *mut [u64; 2]) -> i32 = unsafe { std::mem::transmute(p.add(PAGE + at as usize)) };
        let data = p as *mut u64;
        let now = unsafe { std::arch::x86_64::_rdtsc() };
        let ahead = 1u64 << 40;
        unsafe {
            *data.add(MULT) = 1 << 31; // half a nanosecond
            *data.add(BASE) = 5_000_000_123;
            *data.add(WALL) = 1_700_000_000_000_000_000;
            *data.add(TSC0) = now + ahead; // not reached: no time has passed
        }
        let mut ts = [0; 2];
        assert_eq!((f(1, &mut ts), ts), (0, [5, 123]));
        assert_eq!((f(0, &mut ts), ts), (0, [1_700_000_005, 123]));
        unsafe { *data.add(TSC0) = now - (6 << 31) }; // 3 * 2^31 ns ago
        assert_eq!(f(7, &mut ts), 0);
        let ns = ts[0] * 1_000_000_000 + ts[1] - 5_000_000_123;
        assert!((3 << 31..(3 << 31) + 1_000_000_000).contains(&ns), "{ns}");

        // The wall clock in the other forms, at a fixed time again.
        unsafe { *data.add(TSC0) = now + ahead };
        let tod: extern "sysv64" fn(*mut [u64; 2], *mut [u32; 2]) -> i32 =
            unsafe { std::mem::transmute(p.add(PAGE + sym(&elf, "__vdso_gettimeofday") as usize)) };
        let (mut tv, mut tz) = ([9; 2], [7; 2]);
        assert_eq!((tod(&mut tv, &mut tz), tv, tz), (0, [1_700_000_005, 0], [0, 0]));
        unsafe { *data.add(BASE) = 5_123_456_789 };
        assert_eq!((tod(&mut tv, std::ptr::null_mut()), tv), (0, [1_700_000_005, 123_456]));
        assert_eq!(tod(std::ptr::null_mut(), &mut [7; 2]), 0);
        let time: extern "sysv64" fn(*mut i64) -> i64 = unsafe { std::mem::transmute(p.add(PAGE + sym(&elf, "__vdso_time") as usize)) };
        let mut t = 0;
        assert_eq!((time(&mut t), t), (1_700_000_005, 1_700_000_005));
        assert_eq!(time(std::ptr::null_mut()), 1_700_000_005);
        let getcpu: extern "sysv64" fn(*mut u32, *mut u32, *mut u8) -> i32 =
            unsafe { std::mem::transmute(p.add(PAGE + sym(&elf, "__vdso_getcpu") as usize)) };
        let (mut cpu, mut node) = (5, 6);
        assert_eq!((getcpu(&mut cpu, &mut node, std::ptr::null_mut()), cpu, node), (0, 0, 0));
        assert_eq!(getcpu(std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()), 0);
    }
}
