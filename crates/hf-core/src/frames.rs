//! Page frames: the host memory behind guest pages.
//!
//! Frames are 4 KiB, page-aligned, carved from 2 MiB chunks. Each frame
//! has a fixed *guest-physical address* (its chunk's place in a flat
//! space starting at [`GPA_BASE`]), so a hypervisor partition can map
//! whole chunks once and guest page tables can point at any frame
//! (see [`crate::hv`]). The interpreter just uses the bytes.
//!
//! Freed frames are kept for reuse (and zeroed when handed out again).
//! Frames belong to one thread, like the `Rc` pages that hold them.

use std::cell::RefCell;

pub const FRAME: usize = 4096;
pub const CHUNK: usize = 2 << 20;
/// Guest-physical address of the first chunk's first frame. Below it the
/// hypervisor keeps its own pages.
pub const GPA_BASE: u64 = 1 << 32;

/// Called with each new chunk (host address, guest-physical address, size).
pub type Hook = Box<dyn Fn(*mut u8, u64, usize)>;

#[derive(Default)]
struct Frames {
    chunks: Vec<*mut u8>,
    /// Frames handed out from the newest chunk so far.
    used: usize,
    free: Vec<(*mut u8, u64)>,
    hook: Option<Hook>,
    /// Freed while guest code ran on other processors, whose TLBs may still
    /// lead there: (how many runs had started then, the frame).
    limbo: std::collections::VecDeque<(u64, *mut u8, u64)>,
    /// Runs started so far, and those going on.
    starts: u64,
    going: Vec<u64>,
}

/// Guest code starts running beside this thread: frames freed from now on
/// are kept until [`run_ended`] with the same number.
pub fn run_started() -> u64 {
    FRAMES.with(|f| {
        let mut f = f.borrow_mut();
        f.starts += 1;
        let n = f.starts;
        f.going.push(n);
        n
    })
}

pub fn run_ended(n: u64) {
    FRAMES.with(|f| {
        let mut f = f.borrow_mut();
        f.going.retain(|&x| x != n);
        let first = f.going.iter().copied().min().unwrap_or(u64::MAX);
        while f.limbo.front().is_some_and(|x| x.0 < first) {
            let (_, p, gpa) = f.limbo.pop_front().unwrap();
            f.free.push((p, gpa));
        }
    })
}

thread_local! {
    static FRAMES: RefCell<Frames> = RefCell::new(Frames::default());
}

fn chunk() -> *mut u8 {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn VirtualAlloc(addr: *mut std::ffi::c_void, size: usize, kind: u32, prot: u32) -> *mut std::ffi::c_void;
        }
        // MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE: zeroed.
        let p = unsafe { VirtualAlloc(std::ptr::null_mut(), CHUNK, 0x3000, 0x04) } as *mut u8;
        assert!(!p.is_null(), "out of memory for guest pages");
        p
    }
    #[cfg(not(windows))]
    {
        let layout = std::alloc::Layout::from_size_align(CHUNK, FRAME).unwrap();
        let p = unsafe { std::alloc::alloc_zeroed(layout) };
        assert!(!p.is_null(), "out of memory for guest pages");
        p
    }
}

/// A frame (host address, guest-physical address); `zero`: cleared.
pub fn alloc(zero: bool) -> (*mut u8, u64) {
    FRAMES.with(|f| {
        let mut f = f.borrow_mut();
        if let Some((p, gpa)) = f.free.pop() {
            if zero {
                unsafe { std::ptr::write_bytes(p, 0, FRAME) };
            }
            return (p, gpa);
        }
        if f.chunks.is_empty() || f.used == CHUNK {
            let c = chunk();
            let gpa = GPA_BASE + (f.chunks.len() * CHUNK) as u64;
            if let Some(h) = &f.hook {
                h(c, gpa, CHUNK);
            }
            f.chunks.push(c);
            f.used = 0;
        }
        let i = f.chunks.len() - 1;
        let p = unsafe { f.chunks[i].add(f.used) };
        let gpa = GPA_BASE + (i * CHUNK + f.used) as u64;
        f.used += FRAME;
        // Fresh chunk memory is already zero.
        (p, gpa)
    })
}

pub fn free(p: *mut u8, gpa: u64) {
    // During thread teardown the table may be gone: the memory then goes
    // with the process.
    let _ = FRAMES.try_with(|f| {
        let mut f = f.borrow_mut();
        if f.going.is_empty() {
            f.free.push((p, gpa));
        } else {
            let n = f.starts;
            f.limbo.push_back((n, p, gpa));
        }
    });
}

/// Every chunk so far (host address, guest-physical address, size), and
/// from now on call `hook` for each new one.
pub fn watch(hook: Hook) -> Vec<(*mut u8, u64, usize)> {
    FRAMES.with(|f| {
        let mut f = f.borrow_mut();
        f.hook = Some(hook);
        f.chunks.iter().enumerate().map(|(i, &c)| (c, GPA_BASE + (i * CHUNK) as u64, CHUNK)).collect()
    })
}

/// The host address of the frame at guest-physical `gpa`.
pub fn host(gpa: u64) -> *mut u8 {
    let off = (gpa - GPA_BASE) as usize;
    FRAMES.with(|f| unsafe { f.borrow().chunks[off / CHUNK].add(off % CHUNK) })
}
