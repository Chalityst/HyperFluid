//! `HF_PROFILE=1`: a sampling profiler for the emulator itself (Windows).
//!
//! A background thread pauses the main thread about every millisecond and
//! records its call stack: the time is reported by function (where the CPU
//! was: translated guest code, or which Rust or system function), and the
//! time in system calls by the HyperFluid function that made them.

#[cfg(windows)]
mod win {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    type Handle = *mut c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn GetCurrentThread() -> Handle;
        fn DuplicateHandle(sp: Handle, s: Handle, tp: Handle, t: *mut Handle, access: u32, inherit: i32, opts: u32) -> i32;
        fn SuspendThread(t: Handle) -> u32;
        fn ResumeThread(t: Handle) -> u32;
        fn GetThreadContext(t: Handle, ctx: *mut c_void) -> i32;
        fn GetCurrentThreadStackLimits(low: *mut u64, high: *mut u64);
        fn GetModuleHandleExW(flags: u32, addr: *const c_void, m: *mut Handle) -> i32;
        fn GetModuleFileNameW(m: Handle, buf: *mut u16, n: u32) -> u32;
        fn RtlLookupFunctionEntry(pc: u64, base: *mut u64, history: *mut c_void) -> *mut c_void;
        fn RtlVirtualUnwind(kind: u32, base: u64, pc: u64, entry: *mut c_void, ctx: *mut c_void, data: *mut *mut c_void, frame: *mut u64, ptrs: *mut c_void) -> *mut c_void;
    }
    #[link(name = "dbghelp")]
    unsafe extern "system" {
        fn SymSetOptions(o: u32) -> u32;
        fn SymInitialize(p: Handle, path: *const u8, invade: i32) -> i32;
        fn SymFromAddr(p: Handle, addr: u64, disp: *mut u64, sym: *mut c_void) -> i32;
    }

    #[repr(C, align(16))]
    struct Context([u8; 1232]);

    /// Frames kept per sample.
    const DEPTH: usize = 32;

    pub struct Profiler {
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<Vec<Vec<u64>>>>,
    }

    struct SendHandle(Handle);
    unsafe impl Send for SendHandle {}

    /// Where registers are in a CONTEXT: rbx, rsp, rbp, rsi, rdi, r12..r15.
    const HELD: [usize; 9] = [0x90, 0x98, 0xa0, 0xa8, 0xb0, 0xd8, 0xe0, 0xe8, 0xf0];
    const RSP: usize = 0x98;
    const RIP: usize = 0xf8;
    /// How much of the stack is looked at, from its end.
    const STACK: usize = 64 << 10;

    impl Context {
        fn get(&self, at: usize) -> u64 {
            u64::from_le_bytes(self.0[at..at + 8].try_into().unwrap())
        }

        fn set(&mut self, at: usize, v: u64) {
            self.0[at..at + 8].copy_from_slice(&v.to_le_bytes());
        }
    }

    /// The call stack of registers `c`, whose stack's last `len` bytes are
    /// in `copy`.
    fn unwind(c: &mut Context, copy: &[u64], len: u64) -> Vec<u64> {
        let (old, new) = (c.get(RSP), copy.as_ptr() as u64);
        let mut frames = vec![c.get(RIP)];
        while frames.len() < DEPTH {
            // Pointers into the stack: into the copy instead.
            for at in HELD {
                let v = c.get(at);
                if (old..old + len).contains(&v) {
                    c.set(at, v - old + new);
                }
            }
            let (pc, sp) = (c.get(RIP), c.get(RSP));
            if !(new..new + len - 4096.min(len - 8)).contains(&sp) {
                break;
            }
            let mut base = 0u64;
            // SAFETY: the stack read is the copy; the end (more than a
            // frame's worth) is left out above.
            unsafe {
                let entry = RtlLookupFunctionEntry(pc, &mut base, std::ptr::null_mut());
                if !entry.is_null() {
                    let (mut data, mut frame) = (std::ptr::null_mut(), 0u64);
                    RtlVirtualUnwind(0, base, pc, entry, c.0.as_mut_ptr() as *mut c_void, &mut data, &mut frame, std::ptr::null_mut());
                } else if frames.len() == 1 {
                    // A leaf function: the return address is on top.
                    c.set(RIP, *(sp as *const u64));
                    c.set(RSP, sp + 8);
                } else {
                    break;
                }
            }
            if c.get(RIP) == 0 {
                break;
            }
            frames.push(c.get(RIP));
        }
        frames
    }

    pub fn start() -> Profiler {
        let proc_ = unsafe { GetCurrentProcess() };
        // Undecorated names, symbols loaded when first needed, searched for
        // beside the executable (hf.pdb).
        let dir = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| format!("{}\0", d.display()))).unwrap_or_else(|| "\0".into());
        unsafe {
            SymSetOptions(0x2 | 0x4);
            SymInitialize(proc_, dir.as_ptr(), 1);
        }
        let mut me: Handle = std::ptr::null_mut();
        // DUPLICATE_SAME_ACCESS: a real handle to this thread for the sampler.
        unsafe { DuplicateHandle(proc_, GetCurrentThread(), proc_, &mut me, 0, 0, 2) };
        let target = SendHandle(me);
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let (mut low, mut top) = (0u64, 0u64);
        unsafe { GetCurrentThreadStackLimits(&mut low, &mut top) };
        let thread = std::thread::spawn(move || {
            let t = target;
            let mut stacks = Vec::new();
            let mut copy = vec![0u64; STACK / 8];
            while !s.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(1));
                // While the thread is paused, only copy its registers and
                // stack: it may hold the heap's lock, or the loader's,
                // which unwinding needs.
                let mut c = Context([0; 1232]);
                c.0[0x30..0x34].copy_from_slice(&0x0010_000bu32.to_le_bytes()); // CONTEXT_FULL
                let mut n = 0;
                unsafe {
                    if SuspendThread(t.0) == u32::MAX {
                        break;
                    }
                    if GetThreadContext(t.0, c.0.as_mut_ptr() as *mut c_void) != 0 {
                        let sp = c.get(RSP);
                        if (low..top).contains(&sp) {
                            n = ((top - sp) as usize).min(STACK);
                            std::ptr::copy_nonoverlapping(sp as *const u8, copy.as_mut_ptr() as *mut u8, n);
                        }
                    }
                    ResumeThread(t.0);
                }
                if n > 0 {
                    stacks.push(unwind(&mut c, &copy, n as u64));
                }
            }
            stacks
        });
        Profiler { stop, thread: Some(thread) }
    }

    fn name(pc: u64, jit: Option<(usize, usize)>, cache: &mut HashMap<u64, String>) -> String {
        if jit.is_some_and(|(b, n)| (pc as usize) >= b && (pc as usize) < b + n) {
            return "[translated guest code]".into();
        }
        if let Some(s) = cache.get(&pc) {
            return s.clone();
        }
        let proc_ = unsafe { GetCurrentProcess() };
        let mut buf = vec![0u64; (88 + 512) / 8];
        let raw = buf.as_mut_ptr() as *mut u8;
        unsafe {
            (raw as *mut u32).write(88); // SizeOfStruct
            (raw.add(80) as *mut u32).write(500); // MaxNameLen
        }
        let mut disp = 0u64;
        let s = if unsafe { SymFromAddr(proc_, pc, &mut disp, raw as *mut c_void) } != 0 {
            let len = unsafe { (raw.add(76) as *const u32).read() } as usize;
            String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(raw.add(84), len.min(500)) }).into_owned()
        } else {
            let mut m: Handle = std::ptr::null_mut();
            let mut n = [0u16; 260];
            // FROM_ADDRESS | UNCHANGED_REFCOUNT
            if unsafe { GetModuleHandleExW(0x4 | 0x2, pc as *const c_void, &mut m) } != 0 {
                let k = unsafe { GetModuleFileNameW(m, n.as_mut_ptr(), 260) } as usize;
                let s = String::from_utf16_lossy(&n[..k]);
                format!("[{}]", s.rsplit('\\').next().unwrap_or(&s))
            } else {
                "[unknown]".into()
            }
        };
        cache.insert(pc, s.clone());
        s
    }

    fn table(title: &str, by: HashMap<String, u64>, total: f64, rows: usize) -> String {
        let mut v: Vec<_> = by.into_iter().collect();
        v.sort_by_key(|e| std::cmp::Reverse(e.1));
        let mut s = format!("[profile] {title}\n");
        for (name, n) in v.iter().take(rows) {
            s += &format!("[profile] {:5.1}%  {name}\n", *n as f64 * 100.0 / total);
        }
        s
    }

    impl Profiler {
        /// Stop sampling and describe where the time went.
        pub fn report(mut self, jit: Option<(usize, usize)>) -> String {
            self.stop.store(true, Ordering::Relaxed);
            let stacks = self.thread.take().map(|t| t.join().unwrap_or_default()).unwrap_or_default();
            let total = stacks.len().max(1) as f64;
            let mut cache = HashMap::new();
            let mut leaf: HashMap<String, u64> = HashMap::new();
            let mut inclusive: HashMap<String, u64> = HashMap::new();
            let mut callers: HashMap<String, u64> = HashMap::new();
            for st in &stacks {
                let names: Vec<String> = st.iter().map(|&pc| name(pc, jit, &mut cache)).collect();
                *leaf.entry(names[0].clone()).or_default() += 1;
                let mut seen = std::collections::HashSet::new();
                for n in names.iter().filter(|n| n.starts_with("hf_core::")) {
                    if seen.insert(n) {
                        *inclusive.entry(n.clone()).or_default() += 1;
                    }
                }
                // Time outside HyperFluid: who asked for it.
                if !names[0].starts_with("hf_core::") && !names[0].starts_with('[') {
                    let by = names.iter().find(|n| n.starts_with("hf_core::")).cloned().unwrap_or_else(|| "?".into());
                    *callers.entry(format!("{by}  ->  {}", names[0])).or_default() += 1;
                }
            }
            let mut s = format!("[profile] {} samples\n", stacks.len());
            s += &table("by function (self):", leaf, total, 25);
            s += &table("by HyperFluid function (inclusive):", inclusive, total, 25);
            s += &table("system and library time, by caller:", callers, total, 20);
            s
        }
    }
}

#[cfg(windows)]
pub use win::start;

#[cfg(not(windows))]
pub struct Profiler;

#[cfg(not(windows))]
pub fn start() -> Profiler {
    Profiler
}

#[cfg(not(windows))]
impl Profiler {
    pub fn report(self, _: Option<(usize, usize)>) -> String {
        "[profile] sampling needs Windows\n".into()
    }
}
