//! The vDSO for x86-64 guests: `clock_gettime` answered inside the guest.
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

struct Shared {
    obj: ShmRef,
    data: *mut u64,
}

thread_local! {
    static SHARED: RefCell<Option<Shared>> = const { RefCell::new(None) };
    /// The guest's monotonic time, and the wall clock's offset from it.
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

/// The guest's clock before it runs.
pub fn set_now(mono: u64, wall_base: u64) {
    NOW.with(|n| n.set((mono, wall_base)));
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
    c.extend([0x0f, 0x31]); // rdtsc
    c.extend([0x48, 0xc1, 0xe2, 0x20]); // shl rdx, 32
    c.extend([0x48, 0x09, 0xd0]); // or rax, rdx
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

/// The ELF image: one loadable segment with a symbol table and the code.
pub fn image() -> Vec<u8> {
    const NAMES: &[u8] = b"\0__vdso_clock_gettime\0linux-vdso.so.1\0";
    const SYMS: u64 = 0x100;
    const HASH: u64 = 0x130;
    const STR: u64 = 0x150;
    const DYN: u64 = 0x180;
    const SHDR: u64 = 0x200;
    const CODE: u64 = 0x300;
    let code = clock_gettime(CODE as usize);
    let total = CODE + code.len() as u64;
    let mut b = vec![0u8; total as usize];
    let mut put = |at: u64, bytes: &[u8]| b[at as usize..at as usize + bytes.len()].copy_from_slice(bytes);
    let w = |v: &[u64]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
    let pair = |lo: u32, hi: u32| lo as u64 | (hi as u64) << 32;
    put(0, &[0x7f, b'E', b'L', b'F', 2, 1, 1]);
    put(16, &w(&[pair(3 | 62 << 16, 1), 0, 64, SHDR])); // ET_DYN, x86-64
    put(52, &[64, 0, 56, 0, 2, 0, 64, 0, 3, 0, 2, 0]); // sizes and counts
    put(64, &w(&[pair(1, 5), 0, 0, 0, total, total, 4096])); // PT_LOAD, R X
    put(120, &w(&[pair(2, 4), DYN, DYN, DYN, 7 * 16, 7 * 16, 8])); // PT_DYNAMIC
    put(SYMS + 24, &w(&[pair(1, 0x12 | 1 << 16), CODE, code.len() as u64])); // a global function
    put(HASH, &w(&[pair(1, 2), pair(1, 0), 0])); // one bucket: symbol 1
    put(STR, NAMES);
    put(DYN, &w(&[4, HASH, 5, STR, 6, SYMS, 10, NAMES.len() as u64, 11, 24, 14, 22, 0, 0]));
    put(SHDR + 64, &w(&[pair(0, 11), 2, SYMS, SYMS, 48, pair(2, 1), 8, 24])); // .dynsym
    put(SHDR + 128, &w(&[pair(0, 3), 2, STR, STR, NAMES.len() as u64, 0, 1, 0])); // .dynstr
    put(CODE, &code);
    b
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;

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
        let at = u64::from_le_bytes(elf[0x118 + 8..0x118 + 16].try_into().unwrap());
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
    }
}
