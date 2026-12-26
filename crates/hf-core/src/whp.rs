//! Windows Hypervisor Platform: x86-64 guest code at native speed.
//!
//! HyperFluid runs x86-64 Android programs inside a hypervisor partition
//! with no guest kernel at all: the guest only ever runs in ring 3, and
//! everything a kernel would do comes back to HyperFluid as a VM exit.
//!
//! - `syscall` is left disabled (EFER.SCE clear), so it raises #UD; that
//!   exception is intercepted and HyperFluid's own Linux layer serves the
//!   call, as gVisor does on KVM.
//! - Page faults (#PF) are intercepted too: guest page tables are filled
//!   on demand from HyperFluid's memory model, so copy-on-write, shared
//!   memory and `mprotect` stay HyperFluid's.
//! - Guest-physical memory is host memory mapped into the partition.
//!
//! This module is the thin layer over `WinHvPlatform.dll` (loaded at run
//! time, so HyperFluid still starts where the feature is off) plus the
//! x86-64 state a ring-3-only guest needs.

/// Map flags for [`Vm::map`].
pub const MAP_R: u32 = 1;
pub const MAP_W: u32 = 2;
pub const MAP_X: u32 = 4;

/// Register names (`WHV_REGISTER_NAME`).
pub mod reg {
    pub const RAX: u32 = 0x00;
    pub const RCX: u32 = 0x01;
    pub const RDX: u32 = 0x02;
    pub const RBX: u32 = 0x03;
    pub const RSP: u32 = 0x04;
    pub const RBP: u32 = 0x05;
    pub const RSI: u32 = 0x06;
    pub const RDI: u32 = 0x07;
    pub const R8: u32 = 0x08;
    pub const R9: u32 = 0x09;
    pub const R10: u32 = 0x0A;
    pub const R11: u32 = 0x0B;
    pub const R12: u32 = 0x0C;
    pub const R13: u32 = 0x0D;
    pub const R14: u32 = 0x0E;
    pub const R15: u32 = 0x0F;
    pub const RIP: u32 = 0x10;
    pub const RFLAGS: u32 = 0x11;
    pub const ES: u32 = 0x12;
    pub const CS: u32 = 0x13;
    pub const SS: u32 = 0x14;
    pub const DS: u32 = 0x15;
    pub const FS: u32 = 0x16;
    pub const GS: u32 = 0x17;
    pub const LDTR: u32 = 0x18;
    pub const TR: u32 = 0x19;
    pub const IDTR: u32 = 0x1A;
    pub const GDTR: u32 = 0x1B;
    pub const CR0: u32 = 0x1C;
    pub const CR2: u32 = 0x1D;
    pub const CR3: u32 = 0x1E;
    pub const CR4: u32 = 0x1F;
    pub const XCR0: u32 = 0x27;
    pub const EFER: u32 = 0x2001;
    pub const PAT: u32 = 0x2004;
}

/// The 16-byte `WHV_REGISTER_VALUE`.
#[repr(C, align(16))]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Value(pub [u64; 2]);

impl Value {
    pub fn u64(v: u64) -> Self {
        Value([v, 0])
    }

    /// A segment register: base, limit, selector, attributes.
    pub fn segment(base: u64, limit: u32, selector: u16, attr: u16) -> Self {
        Value([base, limit as u64 | (selector as u64) << 32 | (attr as u64) << 48])
    }

    /// A descriptor table register (GDTR, IDTR).
    pub fn table(base: u64, limit: u16) -> Self {
        Value([(limit as u64) << 48, base])
    }
}

/// Why the guest stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exit {
    /// An intercepted exception: vector, error code, parameter (the
    /// faulting address for #PF), the instruction's address and bytes.
    Exception { vector: u8, error: u32, param: u64, rip: u64, bytes: Vec<u8> },
    /// An access to guest-physical memory with nothing mapped there.
    Memory { gpa: u64, gva: u64, write: bool, rip: u64 },
    /// [`Canceler::cancel`] from another thread.
    Canceled,
    /// Anything else (`WHV_RUN_VP_EXIT_REASON`), with the instruction's address.
    Other { reason: u32, rip: u64 },
}

/// Exception vectors.
pub const UD: u8 = 6;
pub const PF: u8 = 14;

/// Segment attributes: 64-bit ring-3 code, ring-3 data, a busy TSS.
pub const ATTR_CODE3: u16 = 0xA0FB;
pub const ATTR_DATA3: u16 = 0xC0F3;
pub const ATTR_TSS: u16 = 0x008B;
pub const SEL_CODE3: u16 = 0x33;
pub const SEL_DATA3: u16 = 0x2B;
pub const SEL_TSS: u16 = 0x40;

/// Control registers for ring-3 long mode: paging, write protect, SSE.
pub const CR0: u64 = 0x8005_0033; // PG | WP | NE | ET | MP | PE
pub const CR4: u64 = 0x4_0620; // OSXSAVE | OSXMMEXCPT | OSFXSR | PAE
/// Vector state programs may use, which `xgetbv` tells them (some ask it
/// whenever the processor has XSAVE): x87 and SSE, what `fxsave` keeps. No AVX.
pub const XCR0: u64 = 3;
/// LME | LMA | NXE, and no SCE: `syscall` faults (#UD) and comes to us.
pub const EFER: u64 = 0x0D00;

/// Exceptions brought out of the guest. The guest has no IDT: anything not
/// listed here would triple-fault.
pub const EXCEPTIONS: u64 = (1 << 0) | (1 << 1) | (1 << 3) | (1 << 4) | (1 << 5) | (1 << 6) | (1 << 7) | (1 << 12) | (1 << 13) | (1 << 14) | (1 << 16) | (1 << 17) | (1 << 19);

/// Page table entry bits.
pub const PTE_P: u64 = 1;
pub const PTE_W: u64 = 2;
pub const PTE_U: u64 = 4;
pub const PTE_NX: u64 = 1 << 63;

#[cfg(windows)]
pub use win::{available, Canceler, Interrupter, Mapper, Vm};

#[cfg(not(windows))]
pub fn available() -> Result<(), String> {
    Err("Windows Hypervisor Platform needs Windows".into())
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::c_void;

    type Handle = *mut c_void;
    type Hresult = i32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> Handle;
        fn GetProcAddress(m: Handle, name: *const u8) -> *const c_void;
    }

    struct Api {
        get_capability: unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> Hresult,
        create_partition: unsafe extern "system" fn(*mut Handle) -> Hresult,
        setup_partition: unsafe extern "system" fn(Handle) -> Hresult,
        delete_partition: unsafe extern "system" fn(Handle) -> Hresult,
        set_property: unsafe extern "system" fn(Handle, u32, *const c_void, u32) -> Hresult,
        map: unsafe extern "system" fn(Handle, *mut c_void, u64, u64, u32) -> Hresult,
        unmap: unsafe extern "system" fn(Handle, u64, u64) -> Hresult,
        create_vp: unsafe extern "system" fn(Handle, u32, u32) -> Hresult,
        run_vp: unsafe extern "system" fn(Handle, u32, *mut c_void, u32) -> Hresult,
        cancel_vp: unsafe extern "system" fn(Handle, u32, u32) -> Hresult,
        get_regs: unsafe extern "system" fn(Handle, u32, *const u32, u32, *mut Value) -> Hresult,
        set_regs: unsafe extern "system" fn(Handle, u32, *const u32, u32, *const Value) -> Hresult,
        interrupt: unsafe extern "system" fn(Handle, *const [u64; 2], u32) -> Hresult,
        /// (Not in the first versions of the platform.)
        resume_time: Option<unsafe extern "system" fn(Handle) -> Hresult>,
        suspend_time: Option<unsafe extern "system" fn(Handle) -> Hresult>,
        advise: Option<unsafe extern "system" fn(Handle, *const [u64; 2], u32, u32, *const c_void, u32) -> Hresult>,
    }

    fn api() -> Result<&'static Api, String> {
        static API: std::sync::OnceLock<Result<Api, String>> = std::sync::OnceLock::new();
        API.get_or_init(|| {
            let name: Vec<u16> = "WinHvPlatform.dll\0".encode_utf16().collect();
            // SAFETY: loading a system library by name.
            let dll = unsafe { LoadLibraryW(name.as_ptr()) };
            if dll.is_null() {
                return Err("WinHvPlatform.dll is missing (turn on the Windows Hypervisor Platform feature)".into());
            }
            macro_rules! f {
                ($n:literal) => {{
                    // SAFETY: a WinHvPlatform export, called with its documented signature.
                    let p = unsafe { GetProcAddress(dll, concat!($n, "\0").as_ptr()) };
                    if p.is_null() {
                        return Err(format!("WinHvPlatform.dll has no {}", $n));
                    }
                    #[allow(clippy::missing_transmute_annotations)]
                    unsafe {
                        std::mem::transmute(p)
                    }
                }};
            }
            Ok(Api {
                get_capability: f!("WHvGetCapability"),
                create_partition: f!("WHvCreatePartition"),
                setup_partition: f!("WHvSetupPartition"),
                delete_partition: f!("WHvDeletePartition"),
                set_property: f!("WHvSetPartitionProperty"),
                map: f!("WHvMapGpaRange"),
                unmap: f!("WHvUnmapGpaRange"),
                create_vp: f!("WHvCreateVirtualProcessor"),
                run_vp: f!("WHvRunVirtualProcessor"),
                cancel_vp: f!("WHvCancelRunVirtualProcessor"),
                get_regs: f!("WHvGetVirtualProcessorRegisters"),
                set_regs: f!("WHvSetVirtualProcessorRegisters"),
                interrupt: f!("WHvRequestInterrupt"),
                suspend_time: {
                    // SAFETY: as above; null becomes None.
                    unsafe { std::mem::transmute::<*const c_void, Option<unsafe extern "system" fn(Handle) -> Hresult>>(GetProcAddress(dll, c"WHvSuspendPartitionTime".as_ptr() as *const u8)) }
                },
                resume_time: {
                    // SAFETY: as above; null becomes None.
                    unsafe { std::mem::transmute::<*const c_void, Option<unsafe extern "system" fn(Handle) -> Hresult>>(GetProcAddress(dll, c"WHvResumePartitionTime".as_ptr() as *const u8)) }
                },
                advise: {
                    // SAFETY: as above; null becomes None.
                    unsafe { std::mem::transmute::<*const c_void, Option<unsafe extern "system" fn(Handle, *const [u64; 2], u32, u32, *const c_void, u32) -> Hresult>>(GetProcAddress(dll, c"WHvAdviseGpaRange".as_ptr() as *const u8)) }
                },
            })
        })
        .as_ref()
        .map_err(Clone::clone)
    }

    fn check(what: &str, hr: Hresult) -> Result<(), String> {
        if hr < 0 {
            Err(format!("{what} failed: HRESULT {:#010x}", hr as u32))
        } else {
            Ok(())
        }
    }

    /// Whether a hypervisor partition can be made here (Ok) or why not.
    pub fn available() -> Result<(), String> {
        let a = api()?;
        let mut present = 0u32;
        let mut n = 0u32;
        // WHvCapabilityCodeHypervisorPresent
        check("WHvGetCapability", unsafe { (a.get_capability)(0, &mut present as *mut u32 as *mut c_void, 4, &mut n) })?;
        if present == 0 {
            return Err("no hypervisor is running (turn on Windows Hypervisor Platform and reboot)".into());
        }
        Ok(())
    }

    /// A partition, and one of its virtual processors (which `set`, `get` and
    /// `run` are about).
    pub struct Vm {
        a: &'static Api,
        part: Handle,
        vp: u32,
        /// Deletes the partition when dropped.
        owner: bool,
    }

    // SAFETY: the platform's calls may come from any thread; a processor's
    // registers and runs are used by one thread at a time (see `hv`).
    unsafe impl Send for Vm {}

    /// Stops a running [`Vm::run`] from another thread (time slices).
    #[derive(Clone, Copy)]
    pub struct Canceler(usize, u32);

    // SAFETY: WHvCancelRunVirtualProcessor is meant to be called from
    // another thread; the handle is only used for that.
    unsafe impl Send for Canceler {}

    /// Maps memory into a partition from a callback (new frame chunks).
    #[derive(Clone, Copy)]
    pub struct Mapper(usize);

    impl Mapper {
        /// # Safety
        /// The host memory must stay allocated while the partition lives.
        pub unsafe fn map(&self, host: *mut u8, gpa: u64, size: u64) -> Result<(), String> {
            let a = api()?;
            check("WHvMapGpaRange", unsafe { (a.map)(self.0 as Handle, host as *mut c_void, gpa, size, MAP_R | MAP_W | MAP_X) })
        }
    }

    impl Mapper {
        /// Enter `[gpa, gpa + size)` in the hypervisor's own page tables now
        /// (for writing), instead of page by page as the guest first touches
        /// it. Only makes that faster: a failure is no matter.
        pub fn populate(&self, gpa: u64, size: u64) -> bool {
            let Ok(Some(f)) = api().map(|a| a.advise) else { return false };
            // WHvAdviseGpaRangeCodePopulate, {flags: none, access: write}
            let (range, how) = ([gpa, size], [0u32, 1]);
            unsafe { f(self.0 as Handle, &range, 1, 0, how.as_ptr() as *const c_void, 8) >= 0 }
        }
    }

    /// Sends interrupts to a computer's processors ([`Vm::computer`]).
    #[derive(Clone, Copy)]
    pub struct Interrupter(usize);

    impl Interrupter {
        /// A message as PCI devices send it: its address and data.
        pub fn message(&self, addr: u32, data: u32) -> bool {
            let (kind, logical, level) = (data >> 8 & 7, addr >> 2 & 1, data >> 15 & 1);
            let c = [(kind | logical << 8 | level << 12) as u64, (addr >> 12 & 0xff) as u64 | ((data & 0xff) as u64) << 32];
            api().is_ok_and(|a| unsafe { (a.interrupt)(self.0 as Handle, &c, 16) } >= 0)
        }
    }

    impl Canceler {
        pub fn cancel(&self) {
            if let Ok(a) = api() {
                unsafe { (a.cancel_vp)(self.0 as Handle, self.1, 0) };
            }
        }
    }

    impl Vm {
        pub fn new() -> Result<Vm, String> {
            Self::with_processors(1)
        }

        /// A partition with `n` virtual processors; this is the first one's.
        pub fn with_processors(n: u32) -> Result<Vm, String> {
            available()?;
            let a = api()?;
            let mut part: Handle = std::ptr::null_mut();
            check("WHvCreatePartition", unsafe { (a.create_partition)(&mut part) })?;
            let vm = Vm { a, part, vp: 0, owner: true };
            // WHvPartitionPropertyCodeProcessorCount
            vm.property(0x1fff, &n as *const u32 as *const c_void, 4)?;
            // ExtendedVmExits: ExceptionExit (bit 2).
            let ext = 1u64 << 2;
            vm.property(0x1, &ext as *const u64 as *const c_void, 8)?;
            check("WHvSetupPartition", unsafe { (a.setup_partition)(part) })?;
            // ExceptionExitBitmap: after setup.
            vm.property(0x2, &EXCEPTIONS as *const u64 as *const c_void, 8)?;
            for i in 0..n {
                check("WHvCreateVirtualProcessor", unsafe { (a.create_vp)(part, i, 0) })?;
            }
            Ok(vm)
        }

        /// A whole computer for a guest with its own kernel (see
        /// [`crate::linuxvm`]): local APICs are the hypervisor's, exceptions
        /// stay inside. `cpuid` are the answers to change: leaf, then
        /// eax, ebx, ecx, edx.
        pub fn computer(n: u32, cpuid: &[(u32, [u32; 4])]) -> Result<Vm, String> {
            available()?;
            let a = api()?;
            let mut part: Handle = std::ptr::null_mut();
            check("WHvCreatePartition", unsafe { (a.create_partition)(&mut part) })?;
            let vm = Vm { a, part, vp: 0, owner: true };
            vm.property(0x1fff, &n as *const u32 as *const c_void, 4)?;
            // WHvPartitionPropertyCodeLocalApicEmulationMode: xAPIC
            let apic = 1u32;
            vm.property(0x1005, &apic as *const u32 as *const c_void, 4)?;
            // WHvPartitionPropertyCodeCpuidResultList
            let list: Vec<[u32; 8]> = cpuid.iter().map(|(f, r)| [*f, 0, 0, 0, r[0], r[1], r[2], r[3]]).collect();
            if !list.is_empty() {
                vm.property(0x1004, list.as_ptr() as *const c_void, (list.len() * 32) as u32)?;
            }
            check("WHvSetupPartition", unsafe { (a.setup_partition)(part) })?;
            for i in 0..n {
                check("WHvCreateVirtualProcessor", unsafe { (a.create_vp)(part, i, 0) })?;
            }
            Ok(vm)
        }

        /// A number the platform tells about this PC (`WHV_CAPABILITY_CODE`).
        pub fn capability(code: u32) -> Result<u64, String> {
            let (a, mut v, mut n) = (api()?, 0u64, 0u32);
            check("WHvGetCapability", unsafe { (a.get_capability)(code, &mut v as *mut u64 as *mut c_void, 8, &mut n) })?;
            Ok(v)
        }

        /// Run until the guest stops; what for is in `c`
        /// (`WHV_RUN_VP_EXIT_CONTEXT`).
        pub fn run_raw(&self, c: &mut [u64; 32]) -> Result<(), String> {
            check("WHvRunVirtualProcessor", unsafe { (self.a.run_vp)(self.part, self.vp, c.as_mut_ptr() as *mut c_void, 256) })
        }

        /// Processor `vp` of the same partition. The first one's [`Vm`] has to
        /// outlive it.
        pub fn processor(&self, vp: u32) -> Vm {
            Vm { a: self.a, part: self.part, vp, owner: false }
        }

        /// Start the partition's time (its processors' counters), which else
        /// stands still until it first runs. False if this Windows can't.
        pub fn start_time(&self) -> bool {
            self.a.resume_time.is_some_and(|f| unsafe { f(self.part) } >= 0)
        }

        /// Let the partition's time stand still. None of its processors may
        /// run. False if this Windows can't.
        pub fn stop_time(&self) -> bool {
            self.a.suspend_time.is_some_and(|f| unsafe { f(self.part) } >= 0)
        }

        /// Which processor this is.
        pub fn index(&self) -> u32 {
            self.vp
        }

        fn property(&self, code: u32, p: *const c_void, size: u32) -> Result<(), String> {
            check(&format!("WHvSetPartitionProperty({code:#x})"), unsafe { (self.a.set_property)(self.part, code, p, size) })
        }

        pub fn canceler(&self) -> Canceler {
            Canceler(self.part as usize, self.vp)
        }

        pub fn interrupter(&self) -> Interrupter {
            Interrupter(self.part as usize)
        }

        pub fn mapper(&self) -> Mapper {
            Mapper(self.part as usize)
        }

        /// Map `size` bytes of host memory at `host` to guest-physical `gpa`.
        ///
        /// # Safety
        /// The host memory must stay allocated while mapped.
        pub unsafe fn map(&self, host: *mut u8, gpa: u64, size: u64, flags: u32) -> Result<(), String> {
            check("WHvMapGpaRange", unsafe { (self.a.map)(self.part, host as *mut c_void, gpa, size, flags) })
        }

        pub fn unmap(&self, gpa: u64, size: u64) -> Result<(), String> {
            check("WHvUnmapGpaRange", unsafe { (self.a.unmap)(self.part, gpa, size) })
        }

        pub fn set(&self, regs: &[(u32, Value)]) -> Result<(), String> {
            // (Called on every exit: nothing allocated for the usual few.)
            const FEW: usize = 48;
            let mut small = ([0u32; FEW], [Value::default(); FEW]);
            let mut large;
            let n = regs.len();
            let (names, vals) = if n <= FEW {
                (&mut small.0[..n], &mut small.1[..n])
            } else {
                large = (vec![0; n], vec![Value::default(); n]);
                (&mut large.0[..], &mut large.1[..])
            };
            for (k, r) in regs.iter().enumerate() {
                (names[k], vals[k]) = *r;
            }
            check("WHvSetVirtualProcessorRegisters", unsafe { (self.a.set_regs)(self.part, self.vp, names.as_ptr(), n as u32, vals.as_ptr()) })
        }

        pub fn get(&self, names: &[u32]) -> Result<Vec<Value>, String> {
            let mut vals = vec![Value::default(); names.len()];
            self.get_into(names, &mut vals)?;
            Ok(vals)
        }

        /// As [`Vm::get`], into `vals` (one for each name).
        pub fn get_into(&self, names: &[u32], vals: &mut [Value]) -> Result<(), String> {
            assert_eq!(names.len(), vals.len());
            check("WHvGetVirtualProcessorRegisters", unsafe { (self.a.get_regs)(self.part, self.vp, names.as_ptr(), names.len() as u32, vals.as_mut_ptr()) })
        }

        /// Ring-3 long mode with page tables at `cr3`; the GDT, IDT and TSS
        /// are empty placeholders at `sys` (one page, mapped readable).
        pub fn setup_long_mode(&self, cr3: u64, sys: u64) -> Result<(), String> {
            self.set(&[
                (reg::CR0, Value::u64(CR0)),
                (reg::CR4, Value::u64(CR4)),
                (reg::XCR0, Value::u64(XCR0)),
                (reg::EFER, Value::u64(EFER)),
                (reg::CR3, Value::u64(cr3)),
                (reg::PAT, Value::u64(0x0007_0406_0007_0406)),
                (reg::CS, Value::segment(0, 0xffff_ffff, SEL_CODE3, ATTR_CODE3)),
                (reg::SS, Value::segment(0, 0xffff_ffff, SEL_DATA3, ATTR_DATA3)),
                (reg::DS, Value::segment(0, 0xffff_ffff, SEL_DATA3, ATTR_DATA3)),
                (reg::ES, Value::segment(0, 0xffff_ffff, SEL_DATA3, ATTR_DATA3)),
                (reg::FS, Value::segment(0, 0xffff_ffff, SEL_DATA3, ATTR_DATA3)),
                (reg::GS, Value::segment(0, 0xffff_ffff, SEL_DATA3, ATTR_DATA3)),
                (reg::TR, Value::segment(sys + 0x800, 0x67, SEL_TSS, ATTR_TSS)),
                (reg::LDTR, Value::segment(0, 0, 0, 0)),
                (reg::GDTR, Value::table(sys, 0x4f)),
                (reg::IDTR, Value::table(sys + 0x400, 0)),
                (reg::RFLAGS, Value::u64(0x202)),
            ])
        }

        /// Run until the guest stops.
        pub fn run(&self) -> Result<Exit, String> {
            #[repr(C, align(16))]
            struct Ctx([u8; 256]);
            let mut c = Ctx([0; 256]);
            check("WHvRunVirtualProcessor", unsafe { (self.a.run_vp)(self.part, self.vp, c.0.as_mut_ptr() as *mut c_void, 256) })?;
            let b = &c.0;
            let u32_at = |k: usize| u32::from_le_bytes(b[k..k + 4].try_into().unwrap());
            let u64_at = |k: usize| u64::from_le_bytes(b[k..k + 8].try_into().unwrap());
            let rip = u64_at(32);
            Ok(match u32_at(0) {
                // WHvRunVpExitReasonException
                0x1002 => {
                    let n = (b[48] as usize).min(16);
                    Exit::Exception { vector: b[72], error: u32_at(76), param: u64_at(80), rip, bytes: b[52..52 + n].to_vec() }
                }
                // WHvRunVpExitReasonMemoryAccess
                0x1 => Exit::Memory { gpa: u64_at(72), gva: u64_at(80), write: u32_at(68) & 3 == 1, rip },
                // WHvRunVpExitReasonCanceled
                0x2001 => Exit::Canceled,
                reason => Exit::Other { reason, rip },
            })
        }
    }

    impl Drop for Vm {
        fn drop(&mut self) {
            if self.owner {
                unsafe { (self.a.delete_partition)(self.part) };
            }
        }
    }
}

/// Host memory for a guest: page-aligned, zeroed, committed.
#[cfg(windows)]
pub struct HostMem {
    pub ptr: *mut u8,
    pub size: usize,
}

#[cfg(windows)]
impl HostMem {
    pub fn new(size: usize) -> Option<HostMem> {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn VirtualAlloc(addr: *mut std::ffi::c_void, size: usize, kind: u32, prot: u32) -> *mut std::ffi::c_void;
        }
        // MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE
        let p = unsafe { VirtualAlloc(std::ptr::null_mut(), size, 0x3000, 0x04) } as *mut u8;
        (!p.is_null()).then_some(HostMem { ptr: p, size })
    }

    pub fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: `size` bytes, committed and owned by this object.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.size) }
    }
}

#[cfg(windows)]
impl Drop for HostMem {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn VirtualFree(addr: *mut std::ffi::c_void, size: usize, kind: u32) -> i32;
        }
        unsafe { VirtualFree(self.ptr as *mut std::ffi::c_void, 0, 0x8000) };
    }
}

/// Four-level page tables built in a flat guest-physical buffer: `mem` is
/// mapped at guest-physical `base`, and tables come from its first `tables`
/// bytes.
pub struct PageTables {
    pub base: u64,
    next: u64,
    end: u64,
}

impl PageTables {
    /// The PML4 goes at `base`; later tables follow it.
    pub fn new(mem: &mut [u8], base: u64, tables: u64) -> Self {
        mem[..4096].fill(0);
        PageTables { base, next: base + 4096, end: base + tables }
    }

    /// Map 4 KiB page `gva` to `gpa` with entry bits `flags` (P is added).
    pub fn map(&mut self, mem: &mut [u8], gva: u64, gpa: u64, flags: u64) -> Result<(), String> {
        let mut table = self.base;
        for level in (1..4).rev() {
            let idx = (gva >> (12 + 9 * level)) & 0x1ff;
            let at = (table - self.base + idx * 8) as usize;
            let e = u64::from_le_bytes(mem[at..at + 8].try_into().unwrap());
            table = if e & PTE_P != 0 {
                e & 0x000f_ffff_ffff_f000
            } else {
                if self.next >= self.end {
                    return Err("out of page table space".into());
                }
                let t = self.next;
                self.next += 4096;
                let o = (t - self.base) as usize;
                mem[o..o + 4096].fill(0);
                // Upper levels allow everything; the leaf decides.
                mem[at..at + 8].copy_from_slice(&(t | PTE_P | PTE_W | PTE_U).to_le_bytes());
                t
            };
        }
        let at = (table - self.base + ((gva >> 12) & 0x1ff) * 8) as usize;
        mem[at..at + 8].copy_from_slice(&(gpa | flags | PTE_P).to_le_bytes());
        Ok(())
    }
}

/// Run a few instructions in ring 3 and check that `syscall` and a page
/// fault both come back out (`hf hv`). Returns a report.
#[cfg(windows)]
pub fn self_test() -> Result<String, String> {
    let vm = Vm::new()?;
    // Guest-physical layout: 0..64K page tables, 64K system page, then data.
    let mut mem = HostMem::new(1 << 20).ok_or("VirtualAlloc failed")?;
    unsafe { vm.map(mem.ptr, 0, mem.size as u64, MAP_R | MAP_W | MAP_X)? };
    let m = mem.bytes();
    let mut pt = PageTables::new(m, 0, 0x10000);
    let (sys, code, stack, data) = (0x10000u64, 0x11000u64, 0x12000u64, 0x13000u64);
    // mov eax, [0x500000]; mov edi, 42; syscall; jmp $
    let prog = [0x8b, 0x04, 0x25, 0x00, 0x00, 0x50, 0x00, 0xbf, 0x2a, 0x00, 0x00, 0x00, 0x0f, 0x05, 0xeb, 0xfe];
    m[code as usize..code as usize + prog.len()].copy_from_slice(&prog);
    m[data as usize..data as usize + 4].copy_from_slice(&0x1234u32.to_le_bytes());
    pt.map(m, 0x400000, code, PTE_U)?;
    pt.map(m, 0x7fff_f000, stack, PTE_U | PTE_W | PTE_NX)?;
    vm.setup_long_mode(0, sys)?;
    vm.set(&[(reg::RIP, Value::u64(0x400000)), (reg::RSP, Value::u64(0x7fff_fff0))])?;
    let t = std::time::Instant::now();
    let mut report = String::new();
    // 1: the load faults (nothing at 0x500000 yet); map it and go on.
    match vm.run()? {
        Exit::Exception { vector: PF, param: 0x500000, .. } => report += "page fault: caught at 0x500000\n",
        e => return Err(format!("expected a page fault at 0x500000, got {e:?}")),
    }
    pt.map(m, 0x500000, data, PTE_U | PTE_NX)?;
    // 2: syscall raises #UD with rax from the load.
    match vm.run()? {
        Exit::Exception { vector: UD, rip: 0x40000c, ref bytes, .. } if bytes.starts_with(&[0x0f, 0x05]) => {}
        e => return Err(format!("expected syscall (#UD at 0x40000c), got {e:?}")),
    }
    let r = vm.get(&[reg::RAX, reg::RDI])?;
    if (r[0].0[0], r[1].0[0]) != (0x1234, 42) {
        return Err(format!("registers after syscall: rax {:#x} rdi {}", r[0].0[0], r[1].0[0]));
    }
    report += "syscall: caught, rax 0x1234 (loaded), rdi 42\n";
    // 3: round trips, the cost of each syscall exit.
    let n = 20000;
    let t2 = std::time::Instant::now();
    for _ in 0..n {
        vm.set(&[(reg::RIP, Value::u64(0x40000c))])?;
        match vm.run()? {
            Exit::Exception { vector: UD, .. } => {}
            e => return Err(format!("round trip: {e:?}")),
        }
    }
    let each = t2.elapsed().as_secs_f64() / n as f64;
    report += &format!("syscall round trip: {:.2} us ({} exits)\n", each * 1e6, n);
    // 4: what each part costs (the #UD leaves rip at the syscall).
    let time = |f: &mut dyn FnMut() -> Result<(), String>| -> Result<f64, String> {
        let t = std::time::Instant::now();
        for _ in 0..n {
            f()?;
        }
        Ok(t.elapsed().as_secs_f64() / n as f64 * 1e6)
    };
    let gprs: Vec<u32> = (0..16).chain([reg::RIP, reg::RFLAGS]).collect();
    let vals: Vec<(u32, Value)> = gprs.iter().map(|&r| (r, vm.get(&[r]).unwrap()[0])).collect();
    let run = time(&mut || vm.run().map(|_| ()))?;
    let set1 = time(&mut || vm.set(&vals[0..1]))?;
    let set4 = time(&mut || vm.set(&vals[0..4]))?;
    let set18 = time(&mut || vm.set(&vals))?;
    let get1 = time(&mut || vm.get(&gprs[0..1]).map(|_| ()))?;
    let get18 = time(&mut || vm.get(&gprs).map(|_| ()))?;
    let cr3 = time(&mut || vm.set(&[(reg::CR3, Value::u64(0))]))?;
    let run_cr3 = time(&mut || vm.set(&[(reg::CR3, Value::u64(0))]).and_then(|_| vm.run().map(|_| ())))?;
    let xmm: Vec<(u32, Value)> = (0..16).map(|i| (0x1000 + i, Value([i as u64, 0]))).collect();
    let set_xmm = time(&mut || vm.set(&xmm))?;
    let get_xmm = time(&mut || vm.get(&xmm.iter().map(|x| x.0).collect::<Vec<_>>()).map(|_| ()))?;
    // In the guest instead: fxsave [0x600000]; fxrstor [0x600200]; jmp [0x600400]
    let tramp = [0x0f, 0xae, 0x04, 0x25, 0x00, 0x00, 0x60, 0x00, 0x0f, 0xae, 0x0c, 0x25, 0x00, 0x02, 0x60, 0x00, 0xff, 0x24, 0x25, 0x00, 0x04, 0x60, 0x00];
    let (tr, fp) = (code as usize + 0x100, 0x14000usize);
    m[tr..tr + tramp.len()].copy_from_slice(&tramp);
    m[fp + 0x200 + 24..fp + 0x200 + 28].copy_from_slice(&0x1f80u32.to_le_bytes());
    m[fp + 0x400..fp + 0x408].copy_from_slice(&0x40000cu64.to_le_bytes());
    pt.map(m, 0x600000, fp as u64, PTE_U | PTE_W | PTE_NX)?;
    let via = time(&mut || {
        vm.set(&[(reg::RIP, Value::u64(0x400100))])?;
        match vm.run()? {
            Exit::Exception { vector: UD, rip: 0x40000c, .. } => Ok(()),
            e => Err(format!("trampoline: {e:?}")),
        }
    })?;
    let direct = time(&mut || vm.set(&xmm).and_then(|_| vm.run().map(|_| ())))?;
    report += &format!("get 16 XMM {get_xmm:.2} us; switch vector registers in the guest {via:.2} us, by setting them {direct:.2} us\n");
    report += &format!("set CR3 {cr3:.2} us, CR3 then run {run_cr3:.2} us; set 16 XMM {set_xmm:.2} us\n");
    report += &format!("run alone {run:.2} us; set 1/4/18 registers {set1:.2}/{set4:.2}/{set18:.2} us; get 1/18 {get1:.2}/{get18:.2} us\n");
    // 5: after a page fault, may the faulting page's entry change without
    // a TLB flush? (Linux relies on the fault dropping the stale entry.)
    // At 0x400300: mov eax, [0x700000]; syscall. At 0x400310: mov dword
    // [0x700000], 7; syscall.
    let rd = [0x8b, 0x04, 0x25, 0x00, 0x00, 0x70, 0x00, 0x0f, 0x05];
    let wr = [0xc7, 0x04, 0x25, 0x00, 0x00, 0x70, 0x00, 0x07, 0x00, 0x00, 0x00, 0x0f, 0x05];
    m[code as usize + 0x300..code as usize + 0x300 + rd.len()].copy_from_slice(&rd);
    m[code as usize + 0x310..code as usize + 0x310 + wr.len()].copy_from_slice(&wr);
    let (a, b) = (0x16000u64, 0x17000u64);
    let mut stale = 0;
    for i in 0..2000u32 {
        m[a as usize..a as usize + 4].copy_from_slice(&i.to_le_bytes());
        m[b as usize..b as usize + 4].fill(0);
        pt.map(m, 0x700000, a, PTE_U | PTE_NX)?;
        vm.set(&[(reg::CR3, Value::u64(0)), (reg::RIP, Value::u64(0x400300))])?;
        match vm.run()? {
            Exit::Exception { vector: UD, .. } => {}
            e => return Err(format!("read: {e:?}")),
        }
        if vm.get(&[reg::RAX])?[0].0[0] != i as u64 {
            return Err("read the wrong frame".into());
        }
        vm.set(&[(reg::RIP, Value::u64(0x400310))])?;
        match vm.run()? {
            Exit::Exception { vector: PF, param: 0x700000, .. } => {}
            e => return Err(format!("write: expected a page fault, got {e:?}")),
        }
        // Another frame, writable: no flush.
        pt.map(m, 0x700000, b, PTE_U | PTE_W | PTE_NX)?;
        match vm.run()? {
            Exit::Exception { vector: UD, .. } if m[b as usize] == 7 => {}
            Exit::Exception { vector: PF, .. } => stale += 1,
            e => return Err(format!("after the fault: {e:?}, frame b holds {}", m[b as usize])),
        }
    }
    report += &format!("entry changed after a fault, no flush: {stale} of 2000 still stale\n");
    // 6: segment and control registers one by one, and the guest's first
    // touch of a page.
    let mut one = |what: &str, r: Vec<(u32, Value)>| -> Result<(), String> {
        let s = time(&mut || vm.set(&r))?;
        let names: Vec<u32> = r.iter().map(|x| x.0).collect();
        let g = time(&mut || vm.get(&names).map(|_| ()))?;
        let ip = (reg::RIP, Value::u64(0x40000c));
        let mut k = 0u64;
        let between = {
            let mut set = std::time::Duration::ZERO;
            for _ in 0..n {
                // (Another value each time, for what may be one.)
                k += 1;
                let r: Vec<_> = r.iter().map(|x| if matches!(x.0, reg::FS | reg::GS) { (x.0, Value([k & 0xff0, x.1 .0[1]])) } else if x.0 == reg::CS && k % 2 == 1 && r.len() == 2 { (x.0, Value::segment(0, 0xffff_ffff, 0x10, 0xA09B)) } else if x.0 == reg::SS && k % 2 == 1 && r.len() == 2 { (x.0, Value::segment(0, 0xffff_ffff, 0x18, 0xC093)) } else { *x }).chain([ip]).collect();
                let t = std::time::Instant::now();
                vm.set(&r)?;
                set += t.elapsed();
                match vm.run()? {
                    Exit::Exception { vector: UD, .. } => {}
                    e => return Err(format!("{what}: {e:?}")),
                }
            }
            set.as_secs_f64() / n as f64 * 1e6
        };
        report += &format!("{what}: set {s:.2} us, between runs {between:.2} us, get {g:.2} us\n");
        Ok(())
    };
    let seg = |b: u64| Value::segment(b, 0xffff_ffff, SEL_DATA3, ATTR_DATA3);
    one("FS", vec![(reg::FS, seg(0x1000))])?;
    one("FS and GS", vec![(reg::FS, seg(0x1000)), (reg::GS, seg(0))])?;
    one("RIP", vec![(reg::RIP, Value::u64(0x40000c))])?;
    one("RFLAGS", vec![(reg::RFLAGS, Value::u64(0x202))])?;
    one("RSP", vec![(reg::RSP, Value::u64(0x7fff_fff0))])?;
    one("CR3", vec![(reg::CR3, Value::u64(0))])?;
    one("XMM0", vec![(0x1000, Value([1, 2]))])?;
    one("CS",  vec![(reg::CS, Value::segment(0, 0xffff_ffff, SEL_CODE3, ATTR_CODE3))])?;
    one("SS",  vec![(reg::SS, seg(0))])?;
    one("ring 0 and 3 in turn", vec![(reg::CS, Value::segment(0, 0xffff_ffff, SEL_CODE3, ATTR_CODE3)), (reg::SS, seg(0))])?;
    // mov rax, [rdi]; add rdi, 4096; dec ecx; jnz; syscall
    let touch = [0x48, 0x8b, 0x07, 0x48, 0x81, 0xc7, 0x00, 0x10, 0x00, 0x00, 0xff, 0xc9, 0x75, 0xf2, 0x0f, 0x05];
    m[code as usize + 0x400..code as usize + 0x400 + touch.len()].copy_from_slice(&touch);
    let pages = 2560u64; // 10 MiB
    let mut keep = Vec::new();
    let mut tables = HostMem::new(1 << 20).ok_or("VirtualAlloc failed")?;
    unsafe { vm.map(tables.ptr, 1 << 30, tables.size as u64, MAP_R | MAP_W | MAP_X)? };
    // (One top-level entry leads to separate tables.)
    let mut pt2 = PageTables::new(tables.bytes(), 1 << 30, 1 << 20);
    for how in ["never touched", "written by the host", "written by the host, then populated"] {
        let mut b = HostMem::new(pages as usize * 4096).ok_or("VirtualAlloc failed")?;
        let gpa = (2 + keep.len() as u64) << 30;
        unsafe { vm.map(b.ptr, gpa, b.size as u64, MAP_R | MAP_W | MAP_X)? };
        let va = 0x80_0000_0000u64 + gpa;
        for i in 0..pages {
            pt2.map(tables.bytes(), va + i * 4096, gpa + i * 4096, PTE_U | PTE_W | PTE_NX)?;
        }
        let t = std::time::Instant::now();
        if how != "never touched" {
            b.bytes().iter_mut().step_by(4096).for_each(|x| *x = 1);
        }
        let host = t.elapsed();
        let t = std::time::Instant::now();
        let done = how.ends_with("populated") && vm.mapper().populate(gpa, b.size as u64);
        let fill = t.elapsed();
        m[0x800..0x1000].fill(0);
        let top = u64::from_le_bytes(tables.bytes()[8..16].try_into().unwrap());
        m[8..16].copy_from_slice(&top.to_le_bytes());
        vm.set(&[(reg::CR3, Value::u64(0))])?;
        let mut times = Vec::new();
        for _ in 0..2 {
            vm.set(&[(reg::RIP, Value::u64(0x400400)), (reg::RDI, Value::u64(va)), (reg::RCX, Value::u64(pages))])?;
            let t = std::time::Instant::now();
            match vm.run()? {
                Exit::Exception { vector: UD, .. } => {}
                e => return Err(format!("touching pages: {e:?}")),
            }
            times.push(t.elapsed().as_secs_f64() * 1e6 / pages as f64);
        }
        let us = |d: std::time::Duration| d.as_secs_f64() * 1e6 / pages as f64;
        report += &format!("pages {how}{}: host {:.2} us, populate {:.2} us; guest's first touch {:.2} us, second {:.2} us each\n", if done { " (done)" } else { "" }, us(host), us(fill), times[0], times[1]);
        keep.push(b);
    }
    report += &format!("total {:.1} ms\n", t.elapsed().as_secs_f64() * 1e3);
    Ok(report)
}
