//! Guest virtual memory: a sparse address space made of 4 KiB pages.
//!
//! The address space is a set of *mappings*: address ranges with
//! read/write/execute permissions, backed by anonymous memory or by a
//! shared [`Shm`] object. Pages are allocated when first written (shared
//! ones when first touched), so a multi-GiB `PROT_NONE` reservation costs
//! nothing, and reading an untouched anonymous page sees a shared zero page.
//!
//! Loads and stores go through a small software TLB (one for reads, one for
//! writes, one for instruction fetch) that maps a virtual page straight to
//! its host bytes. A miss walks the page table, faults the page in, checks
//! permissions and refills the entry. Stores only take the fast path on
//! pages that are writable, private to this process and hold no decoded
//! instructions.
//!
//! - `fork` shares every private page copy-on-write: the first write by
//!   either side copies it (or simply takes it when nobody else holds it).
//! - Shared mappings (`MAP_SHARED`, memfd, ashmem) point at the very same
//!   pages in every process, so they are coherent with no extra work.
//! - Each page carries its own decoded-instruction cache, filled as code
//!   runs from it. Writes to the page through the slow path (the only path
//!   that can reach a page with code) invalidate the affected instructions.
//! - Top Byte Ignore, as on Linux: bits 63..56 of data addresses are a tag.
//!
//! Accesses return `Err(addr)` with the faulting address; the machine turns
//! that into a [`crate::Fault`] carrying the PC.

use std::cell::{Cell, RefCell, UnsafeCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use crate::decode::Op;
use crate::jit::JitPage;

pub const PAGE_SHIFT: u32 = 12;
pub const PAGE: usize = 1 << PAGE_SHIFT;
/// Instruction slots per page.
pub(crate) const SLOTS: usize = PAGE / 4;
/// Address bits that select memory (the top byte is ignored).
pub const TAG_MASK: u64 = 0x00ff_ffff_ffff_ffff;

pub const PROT_R: u8 = 1;
pub const PROT_W: u8 = 2;
pub const PROT_X: u8 = 4;
pub const PROT_RWX: u8 = 7;

pub(crate) const TLB: usize = 256;
const FTLB: usize = 64;
const NO_PAGE: u64 = u64::MAX;

/// What every untouched anonymous page reads as.
static ZERO_PAGE: [u8; PAGE] = [0; PAGE];

thread_local! {
    /// The same for guests run by a hypervisor: one zero frame, never written.
    static ZERO_FRAME: u64 = crate::frames::alloc(true).1;
}

fn zero_frame() -> u64 {
    ZERO_FRAME.with(|z| *z)
}

// ---------------------------------------------------------------- pages

/// One 4 KiB page, shared by reference between mappings, processes
/// (copy-on-write or `MAP_SHARED`) and shared memory objects.
pub struct Page {
    /// The page's bytes: a page-aligned frame (see [`crate::frames`]).
    frame: *mut u8,
    /// The frame's guest-physical address, for a hypervisor's page tables.
    gpa: u64,
    /// Decoded instructions, allocated when code first runs from the page.
    code: UnsafeCell<Option<Box<[Op]>>>,
    /// Translated blocks starting in this page (see [`crate::jit`]),
    /// allocated with `code` and cleared whenever it is invalidated.
    jit: UnsafeCell<Option<Box<JitPage>>>,
}

type PageRef = Rc<Page>;

impl Drop for Page {
    fn drop(&mut self) {
        crate::frames::free(self.frame, self.gpa);
    }
}

impl Page {
    fn new() -> PageRef {
        let (frame, gpa) = crate::frames::alloc(true);
        Rc::new(Page { frame, gpa, code: UnsafeCell::new(None), jit: UnsafeCell::new(None) })
    }

    fn copy(&self) -> PageRef {
        let (frame, gpa) = crate::frames::alloc(false);
        unsafe { std::ptr::copy_nonoverlapping(self.frame, frame, PAGE) };
        Rc::new(Page { frame, gpa, code: UnsafeCell::new(None), jit: UnsafeCell::new(None) })
    }

    fn bytes(&self) -> *mut u8 {
        self.frame
    }

    fn has_code(&self) -> bool {
        unsafe { (*self.code.get()).is_some() }
    }

    /// The decoded-instruction table (created on first use; `true` if new).
    fn code(&self) -> (*mut Op, bool) {
        let c = unsafe { &mut *self.code.get() };
        let new = c.is_none();
        let t = c.get_or_insert_with(|| vec![Op::Undecoded; SLOTS].into_boxed_slice());
        (t.as_mut_ptr(), new)
    }

    /// The translated-block table (created on first use).
    fn jit(&self) -> *mut JitPage {
        let j = unsafe { &mut *self.jit.get() };
        &mut **j.get_or_insert_with(JitPage::new)
    }

    /// Bytes `[off, off + len)` changed: forget instructions decoded there.
    fn invalidate(&self, off: usize, len: usize) {
        if let Some(j) = unsafe { &mut *self.jit.get() } {
            // A block may run on past the bytes that changed: drop them all.
            j.clear();
        }
        if let Some(t) = unsafe { &mut *self.code.get() } {
            for slot in &mut t[off / 4..(off + len).div_ceil(4).min(SLOTS)] {
                *slot = Op::Undecoded;
            }
        }
    }

    fn read_into(&self, off: usize, buf: &mut [u8]) {
        unsafe { std::ptr::copy_nonoverlapping(self.bytes().add(off), buf.as_mut_ptr(), buf.len()) }
    }

    fn write_from(&self, off: usize, data: &[u8]) {
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.bytes().add(off), data.len()) }
        self.invalidate(off, data.len());
    }
}

// ---------------------------------------------------------------- shared memory objects

/// A shared memory object: the contents of a memfd or ashmem region, or of
/// a `MAP_SHARED | MAP_ANONYMOUS` mapping. Its pages are mapped directly
/// into every process that maps it.
#[derive(Default)]
pub struct Shm {
    pages: Vec<Option<PageRef>>,
    len: usize,
    /// `F_SEAL_*` bits (memfd).
    pub seals: u32,
    /// ashmem's region name.
    pub name: String,
    /// Where pages not made yet come from (read-only files; zeros if None).
    src: Option<crate::pack::Source>,
}

pub type ShmRef = Rc<RefCell<Shm>>;

impl Shm {
    pub fn new(len: usize, name: &str) -> ShmRef {
        Rc::new(RefCell::new(Shm { len, name: name.into(), ..Default::default() }))
    }

    /// An object with these contents, copied page by page when touched.
    pub fn from_source(src: crate::pack::Source, name: &str) -> ShmRef {
        Rc::new(RefCell::new(Shm { len: src.bytes().len(), name: name.into(), src: Some(src), ..Default::default() }))
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Page `i` of the object (allocated on first use).
    fn page(&mut self, i: usize) -> PageRef {
        if self.pages.len() <= i {
            self.pages.resize(i + 1, None);
        }
        let src = &self.src;
        self.pages[i]
            .get_or_insert_with(|| {
                let p = Page::new();
                if let Some(b) = src.as_ref().and_then(|s| s.bytes().get(i * PAGE..)) {
                    p.write_from(0, &b[..b.len().min(PAGE)]);
                }
                p
            })
            .clone()
    }

    /// Page `i` if it costs no more than a copy: it exists, or is a
    /// read-only file's.
    fn at_hand(&mut self, i: usize) -> Option<PageRef> {
        if self.src.is_some() && i * PAGE < self.len {
            return Some(self.page(i));
        }
        self.existing(i)
    }

    /// Where page `i` is in host memory, if it exists.
    pub fn host_page(&self, i: usize) -> Option<*mut u8> {
        self.existing(i).map(|p| p.bytes())
    }

    /// Page `i`, if it exists already.
    fn existing(&self, i: usize) -> Option<PageRef> {
        self.pages.get(i)?.clone()
    }

    /// Grow (with zeros) or shrink.
    pub fn set_len(&mut self, len: usize) {
        if len < self.len {
            if !len.is_multiple_of(PAGE) {
                if let Some(Some(p)) = self.pages.get(len / PAGE) {
                    p.write_from(len % PAGE, &ZERO_PAGE[len % PAGE..]);
                }
            }
            self.pages.truncate(len.div_ceil(PAGE));
        }
        self.len = len;
    }

    pub fn read_at(&self, off: usize, buf: &mut [u8]) -> usize {
        let n = buf.len().min(self.len.saturating_sub(off));
        let mut done = 0;
        while done < n {
            let at = off + done;
            let k = (PAGE - at % PAGE).min(n - done);
            match self.pages.get(at / PAGE) {
                Some(Some(p)) => p.read_into(at % PAGE, &mut buf[done..done + k]),
                _ => match &self.src {
                    Some(s) => buf[done..done + k].copy_from_slice(&s.bytes()[at..at + k]),
                    None => buf[done..done + k].fill(0),
                },
            }
            done += k;
        }
        n
    }

    /// Write, growing the object as needed.
    pub fn write_at(&mut self, off: usize, data: &[u8]) {
        let mut done = 0;
        while done < data.len() {
            let at = off + done;
            let k = (PAGE - at % PAGE).min(data.len() - done);
            self.page(at / PAGE).write_from(at % PAGE, &data[done..done + k]);
            done += k;
        }
        self.len = self.len.max(off + data.len());
    }
}

// ---------------------------------------------------------------- address space

#[derive(Clone)]
enum Backing {
    Anon,
    /// A window of a shared object, starting at this offset.
    Shm(ShmRef, u64),
    /// A private copy-on-write view of a shared object (a file's cached
    /// pages): pages are shared until written, like a private file mapping
    /// on Linux. Every process mapping a library shares its code pages,
    /// and with them the decoded and translated instructions.
    File(ShmRef, u64),
}

impl Backing {
    /// The same backing, for the part of a mapping `delta` bytes further on.
    fn skip(&self, delta: u64) -> Backing {
        match self {
            Backing::Anon => Backing::Anon,
            Backing::Shm(o, off) => Backing::Shm(o.clone(), off + delta),
            Backing::File(o, off) => Backing::File(o.clone(), off + delta),
        }
    }
}

#[derive(Clone)]
struct Vma {
    end: u64,
    prot: u8,
    backing: Backing,
    /// The file it maps, and the file offset at the mapping's start
    /// (for `/proc/self/maps` and backtraces).
    file: Option<(Rc<str>, u64)>,
}

impl Vma {
    /// The part of this mapping from `delta` bytes in, ending at `end`.
    fn tail(&self, delta: u64, end: u64) -> Vma {
        Vma { end, prot: self.prot, backing: self.backing.skip(delta), file: self.file.as_ref().map(|(n, o)| (n.clone(), o + delta)) }
    }
}

/// One line of `/proc/self/maps`.
pub struct MapInfo {
    pub start: u64,
    pub end: u64,
    pub prot: u8,
    pub shared: bool,
    pub file: Option<(Rc<str>, u64)>,
}

/// Pages entered in the guest page tables per fault, at most (an aligned
/// window): each fault is a costly exit from the hypervisor.
/// `HF_FAULT_AROUND=1` maps only the page that faulted.
fn fault_around() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("HF_FAULT_AROUND").ok().and_then(|v| v.parse().ok()).unwrap_or(16).clamp(1, 512))
}

/// Pages of anonymous memory allocated ahead of a write fault, at most,
/// while faults run upwards: a run starts with the rest of the fault-around
/// window and doubles with each fault. `HF_FAULT_AHEAD=0`: never past the
/// window.
fn fault_ahead() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("HF_FAULT_AHEAD").ok().and_then(|v| v.parse().ok()).unwrap_or(64).min(512))
}

/// Copy-on-write pages copied ahead of a write fault, at most, while writes
/// run upwards (a run starts with [`COW_START`] and doubles).
/// `HF_COW_AHEAD=0`: only the page written.
fn cow_ahead() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("HF_COW_AHEAD").ok().and_then(|v| v.parse().ok()).unwrap_or(32).min(512))
}

const COW_START: u64 = 4;

/// Whether `fork` copies the guest page tables. `HF_FORK_PTES=0`: the child
/// starts with none, and faults on every page.
fn fork_ptes() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("HF_FORK_PTES").map_or(true, |v| v != "0"))
}

/// Runs of upward write faults followed at once (threads fill memory side
/// by side).
const RUNS: usize = 8;

/// A run of write faults: the page the next one is expected on, and how
/// many pages the last one covered.
#[derive(Clone, Copy, Default)]
struct Run {
    next: u64,
    n: u64,
}

#[derive(Clone)]
struct Pte {
    page: PageRef,
    prot: u8,
    /// Private page still shared with a fork: copy before writing.
    cow: bool,
    /// From a shared mapping (never copied).
    shared: bool,
}

impl Pte {
    /// The guest page table entry that stands for this page.
    fn leaf(&self) -> u64 {
        use crate::gpt::{NX, P, SHARED, U, W};
        let mut e = self.page.gpa | P | U;
        if self.shared {
            e |= SHARED;
        }
        if self.prot & PROT_W != 0 && !self.cow {
            e |= W;
        }
        if self.prot & PROT_X == 0 {
            e |= NX;
        }
        e
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct TlbEntry {
    vpn: u64,
    ptr: *mut u8,
}

const EMPTY: TlbEntry = TlbEntry { vpn: NO_PAGE, ptr: std::ptr::null_mut() };

#[derive(Clone, Copy)]
struct FetchEntry {
    vpn: u64,
    ops: *mut Op,
    bytes: *const u8,
    jit: *mut JitPage,
}

const NO_FETCH: FetchEntry = FetchEntry { vpn: NO_PAGE, ops: std::ptr::null_mut(), bytes: std::ptr::null(), jit: std::ptr::null_mut() };

#[derive(Default)]
struct Space {
    /// start -> mapping; mappings never overlap.
    vmas: BTreeMap<u64, Vma>,
    /// Virtual page number -> page, for pages that exist.
    ptes: BTreeMap<u64, Pte>,
}

impl Space {
    /// Mappings overlapping `[addr, end)`.
    fn overlapping(&self, addr: u64, end: u64) -> Vec<(u64, Vma)> {
        self.vmas.range(..end).rev().take_while(|(_, v)| v.end > addr).map(|(&a, v)| (a, v.clone())).collect()
    }

    fn find(&self, addr: u64) -> Option<(u64, &Vma)> {
        self.vmas.range(..=addr).next_back().filter(|(_, v)| v.end > addr).map(|(&a, v)| (a, v))
    }

    /// Cut mappings so none crosses `at`.
    fn split(&mut self, at: u64) {
        if let Some((start, v)) = self.find(at).map(|(s, v)| (s, v.clone())) {
            if start < at {
                self.vmas.insert(start, Vma { end: at, ..v.clone() });
                self.vmas.insert(at, v.tail(at - start, v.end));
            }
        }
    }

    fn page_keys(&self, addr: u64, end: u64) -> Vec<u64> {
        self.ptes.range(addr >> PAGE_SHIFT..end.div_ceil(PAGE as u64)).map(|(&p, _)| p).collect()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Access {
    Read,
    Write,
    Exec,
}

pub struct Memory {
    base: u64,
    size: u64,
    space: RefCell<Space>,
    /// x86-64 page tables for a hypervisor, when one runs this address
    /// space (see [`crate::hv`]): kept in step with every change here.
    pub(crate) gpt: RefCell<Option<crate::gpt::Gpt>>,
    pub(crate) rtlb: Box<[Cell<TlbEntry>; TLB]>,
    pub(crate) wtlb: Box<[Cell<TlbEntry>; TLB]>,
    ftlb: Box<[Cell<FetchEntry>; FTLB]>,
    /// Recent runs of guest write faults, newest first.
    runs: Cell<[Run; RUNS]>,
}

impl Memory {
    /// An address space whose range is `[base, base + size)`, all of it
    /// mapped read/write/execute (raw images, tests).
    pub fn new(base: u64, size: usize) -> Self {
        let m = Self::empty(base, size);
        if size > 0 {
            m.map_anon(base, (size as u64).div_ceil(PAGE as u64) * PAGE as u64, PROT_RWX);
        }
        m
    }

    /// An address space with nothing mapped; `[base, base + size)` is where
    /// mappings go.
    pub fn empty(base: u64, size: usize) -> Self {
        Self {
            base,
            size: size as u64,
            space: RefCell::new(Space::default()),
            gpt: RefCell::new(None),
            rtlb: Box::new(std::array::from_fn(|_| Cell::new(EMPTY))),
            wtlb: Box::new(std::array::from_fn(|_| Cell::new(EMPTY))),
            ftlb: Box::new(std::array::from_fn(|_| Cell::new(NO_FETCH))),
            runs: Cell::default(),
        }
    }

    pub fn base(&self) -> u64 {
        self.base
    }

    /// Size of the address range.
    pub fn len(&self) -> usize {
        self.size as usize
    }

    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// Forget every cached translation. Needed after the page table changes,
    /// and when the process is switched back in (another process may have
    /// run code from a page this one shares, which makes it a code page).
    pub fn flush(&self) {
        for e in self.rtlb.iter().chain(self.wtlb.iter()) {
            e.set(EMPTY);
        }
        for e in self.ftlb.iter() {
            e.set(NO_FETCH);
        }
    }

    /// Translations in `[addr, end)` changed: forget cached ones (the
    /// software TLBs, and guest page table entries).
    fn changed(&self, addr: u64, end: u64) {
        self.flush();
        if let Some(g) = self.gpt.borrow_mut().as_mut() {
            g.clear(addr & TAG_MASK & !(PAGE as u64 - 1), (end & TAG_MASK).div_ceil(PAGE as u64) * PAGE as u64);
        }
    }

    fn flush_page(&self, vpn: u64) {
        if let Some(g) = self.gpt.borrow_mut().as_mut() {
            g.clear(vpn << PAGE_SHIFT, (vpn + 1) << PAGE_SHIFT);
        }
        let i = vpn as usize % TLB;
        self.rtlb[i].set(EMPTY);
        self.wtlb[i].set(EMPTY);
        self.ftlb[vpn as usize % FTLB].set(NO_FETCH);
    }

    // ------------------------------------------------------------ mappings

    /// Map fresh zero-filled memory at `[addr, addr + len)` (page-aligned),
    /// replacing whatever was there.
    pub fn map_anon(&self, addr: u64, len: u64, prot: u8) {
        self.unmap(addr, len);
        self.space.borrow_mut().vmas.insert(addr, Vma { end: addr + len, prot, backing: Backing::Anon, file: None });
    }

    /// Map `len` bytes of `obj` from offset `off` (page-aligned), shared.
    pub fn map_shared(&self, addr: u64, len: u64, prot: u8, obj: ShmRef, off: u64) {
        self.unmap(addr, len);
        self.space.borrow_mut().vmas.insert(addr, Vma { end: addr + len, prot, backing: Backing::Shm(obj, off), file: None });
    }

    /// Map `len` bytes of `obj` from offset `off` (page-aligned), private:
    /// its pages are shared until written, then copied.
    pub fn map_file(&self, addr: u64, len: u64, prot: u8, obj: ShmRef, off: u64) {
        self.unmap(addr, len);
        self.space.borrow_mut().vmas.insert(addr, Vma { end: addr + len, prot, backing: Backing::File(obj, off), file: None });
    }

    /// Record that `[addr, addr + len)` maps `path` from file offset `off`.
    pub fn name(&self, addr: u64, len: u64, path: &str, off: u64) {
        let end = addr + len;
        let name: Rc<str> = path.into();
        let mut s = self.space.borrow_mut();
        s.split(addr);
        s.split(end);
        for (start, _) in s.overlapping(addr, end) {
            s.vmas.get_mut(&start).unwrap().file = Some((name.clone(), off + (start - addr)));
        }
    }

    /// The mappings, in address order.
    pub fn maps(&self) -> Vec<MapInfo> {
        let s = self.space.borrow();
        s.vmas
            .iter()
            .map(|(&start, v)| MapInfo { start, end: v.end, prot: v.prot, shared: matches!(v.backing, Backing::Shm(..)), file: v.file.clone() })
            .collect()
    }

    /// `addr` as "file+offset" (or the bare address).
    pub fn symbolize(&self, addr: u64) -> String {
        let s = self.space.borrow();
        match s.find(addr & TAG_MASK) {
            Some((start, Vma { file: Some((n, off)), .. })) => format!("{n}+{:#x}", off + (addr & TAG_MASK) - start),
            _ => format!("{addr:#x}"),
        }
    }

    /// Remove mappings in `[addr, addr + len)` (page-aligned).
    pub fn unmap(&self, addr: u64, len: u64) {
        let end = addr + len;
        let mut s = self.space.borrow_mut();
        s.split(addr);
        s.split(end);
        for (start, _) in s.overlapping(addr, end) {
            s.vmas.remove(&start);
        }
        for p in s.page_keys(addr, end) {
            s.ptes.remove(&p);
        }
        drop(s);
        self.changed(addr, end);
    }

    /// Whether all of `[addr, addr + len)` is mapped.
    /// Is no part of `[addr, addr+len)` mapped?
    pub fn is_free(&self, addr: u64, len: u64) -> bool {
        let (addr, end) = (addr & TAG_MASK, (addr & TAG_MASK).saturating_add(len));
        self.space.borrow().vmas.range(..end).next_back().is_none_or(|(_, v)| v.end <= addr)
    }

    /// The highest free, page-aligned `len` bytes within `[lo, hi)`.
    pub fn find_free(&self, lo: u64, hi: u64, len: u64) -> Option<u64> {
        let s = self.space.borrow();
        let mut end = hi;
        // Walk mappings downward from `hi`, looking at the gap above each.
        for (&start, v) in s.vmas.range(..hi).rev() {
            if v.end <= end && end - v.end >= len {
                return Some(end - len).filter(|&a| a >= lo);
            }
            end = end.min(start);
            if end < lo + len {
                return None;
            }
        }
        (end >= lo + len).then(|| end - len)
    }

    pub fn is_mapped(&self, addr: u64, len: u64) -> bool {
        let (addr, end) = (addr & TAG_MASK, (addr & TAG_MASK) + len);
        let s = self.space.borrow();
        let mut at = addr;
        while at < end {
            match s.find(at) {
                Some((_, v)) => at = v.end,
                None => return false,
            }
        }
        true
    }

    /// `mprotect`: change permissions; false (and no change) if part of
    /// the range is unmapped.
    pub fn protect(&self, addr: u64, len: u64, prot: u8) -> bool {
        if !self.is_mapped(addr, len) {
            return false;
        }
        let end = addr + len;
        let mut s = self.space.borrow_mut();
        s.split(addr);
        s.split(end);
        for (start, _) in s.overlapping(addr, end) {
            s.vmas.get_mut(&start).unwrap().prot = prot;
        }
        for (_, p) in s.ptes.range_mut(addr >> PAGE_SHIFT..end.div_ceil(PAGE as u64)) {
            p.prot = prot;
        }
        drop(s);
        self.changed(addr, end);
        true
    }

    /// Move the mappings and pages of `[from, from + len)` to `to` (which
    /// must be free), as `mremap` does.
    pub fn remap(&self, from: u64, len: u64, to: u64) {
        self.move_pages(from, len, to, false)
    }

    /// As [`Memory::remap`], but `[from, from + len)` stays mapped, emptied:
    /// private memory reads as zero there (`MREMAP_DONTUNMAP`).
    pub fn remap_keep(&self, from: u64, len: u64, to: u64) {
        self.move_pages(from, len, to, true)
    }

    fn move_pages(&self, from: u64, len: u64, to: u64, keep: bool) {
        let end = from + len;
        let mut s = self.space.borrow_mut();
        s.split(from);
        s.split(end);
        for (start, v) in s.overlapping(from, end) {
            if !keep {
                s.vmas.remove(&start);
            }
            s.vmas.insert(to + (start - from), Vma { end: to + (v.end - from), ..v });
        }
        for p in s.page_keys(from, end) {
            let pte = s.ptes.remove(&p).unwrap();
            s.ptes.insert((to >> PAGE_SHIFT) + (p - (from >> PAGE_SHIFT)), pte);
        }
        drop(s);
        self.changed(from, end);
        self.changed(to, to + len);
    }

    /// `MADV_DONTNEED`: private pages read as zero again (shared ones keep
    /// their contents, as on Linux).
    pub fn discard(&self, addr: u64, len: u64) {
        let end = addr + len;
        let mut s = self.space.borrow_mut();
        for p in s.page_keys(addr, end) {
            if !s.ptes[&p].shared {
                s.ptes.remove(&p);
            }
        }
        drop(s);
        self.changed(addr, end);
    }

    /// The permissions at `addr`, if it is mapped.
    pub fn prot_at(&self, addr: u64) -> Option<u8> {
        self.space.borrow().find(addr & TAG_MASK).map(|(_, v)| v.prot)
    }

    /// Copy for `fork`: same mappings; private pages become copy-on-write
    /// on both sides, shared pages stay shared.
    pub fn fork(&self) -> Memory {
        let child = Memory::empty(self.base, self.size as usize);
        {
            let mut s = self.space.borrow_mut();
            for p in s.ptes.values_mut() {
                if !p.shared {
                    p.cow = true;
                }
            }
            let mut c = child.space.borrow_mut();
            c.vmas = s.vmas.clone();
            c.ptes = s.ptes.clone();
        }
        self.flush();
        if let Some(g) = self.gpt.borrow_mut().as_mut() {
            g.protect_all(fork_ptes());
            if fork_ptes() {
                // The child holds the same pages, so the same entries stand.
                *child.gpt.borrow_mut() = Some(g.duplicate());
            }
        }
        child
    }

    /// Pages that exist (resident memory, in pages).
    pub fn resident_pages(&self) -> usize {
        self.space.borrow().ptes.len()
    }

    // ------------------------------------------------------------ translation

    /// Find (or fault in) the page `vpn` for `access`, checking permissions
    /// unless `privileged`. Fills the matching TLB. Returns the page's bytes.
    fn translate(&self, vpn: u64, access: Access, privileged: bool) -> Option<*mut u8> {
        let need = match access {
            Access::Read => PROT_R,
            Access::Write => PROT_W,
            Access::Exec => PROT_X,
        };
        let mut s = self.space.borrow_mut();
        if !s.ptes.contains_key(&vpn) {
            let addr = vpn << PAGE_SHIFT;
            let (start, v) = s.find(addr)?;
            if !privileged && v.prot & need == 0 {
                return None;
            }
            let (prot, shared, cow, page) = match &v.backing {
                // An untouched anonymous page reads as zeros without existing.
                Backing::Anon if access == Access::Read => {
                    let ptr = ZERO_PAGE.as_ptr() as *mut u8;
                    if v.prot & PROT_R != 0 {
                        self.rtlb[vpn as usize % TLB].set(TlbEntry { vpn, ptr });
                    }
                    return Some(ptr);
                }
                Backing::Anon => (v.prot, false, false, Page::new()),
                Backing::Shm(obj, off) => {
                    let i = ((off + addr - start) >> PAGE_SHIFT) as usize;
                    (v.prot, true, false, obj.borrow_mut().page(i))
                }
                Backing::File(obj, off) => {
                    let i = ((off + addr - start) >> PAGE_SHIFT) as usize;
                    (v.prot, false, true, obj.borrow_mut().page(i))
                }
            };
            s.ptes.insert(vpn, Pte { page, prot, cow, shared });
            self.flush_page(vpn);
        }
        let p = s.ptes.get_mut(&vpn).unwrap();
        if !privileged && p.prot & need == 0 {
            return None;
        }
        let ptr = match access {
            Access::Read => {
                let ptr = p.page.bytes();
                if p.prot & PROT_R != 0 {
                    self.rtlb[vpn as usize % TLB].set(TlbEntry { vpn, ptr });
                }
                ptr
            }
            Access::Write => {
                if p.cow {
                    if Rc::strong_count(&p.page) > 1 {
                        p.page = p.page.copy();
                    }
                    p.cow = false;
                    self.flush_page(vpn);
                }
                let ptr = p.page.bytes();
                if p.prot & PROT_W != 0 && !p.page.has_code() {
                    self.wtlb[vpn as usize % TLB].set(TlbEntry { vpn, ptr });
                }
                ptr
            }
            Access::Exec => p.page.bytes(),
        };
        Some(ptr)
    }

    /// A guest page fault at `va` (for a hypervisor): fault the page in as
    /// this access would, and enter it in the guest page tables. False if
    /// the access is not allowed (the guest gets SIGSEGV).
    pub(crate) fn guest_fault(&self, va: u64, write: bool, exec: bool) -> bool {
        use crate::gpt::{Gpt, NX, P, U};
        let vpn = (va & TAG_MASK) >> PAGE_SHIFT;
        let access = if write {
            Access::Write
        } else if exec {
            Access::Exec
        } else {
            Access::Read
        };
        let stale = self.gpt.borrow().as_ref().is_some_and(|g| g.stale);
        if self.translate(vpn, access, false).is_none() {
            return false;
        }
        let leaf = {
            let s = self.space.borrow();
            match s.ptes.get(&vpn) {
                Some(p) => p.leaf(),
                // Untouched anonymous memory: the shared zero frame, read-only.
                None => {
                    let prot = s.find(vpn << PAGE_SHIFT).map_or(0, |(_, v)| v.prot);
                    zero_frame() | P | U | if prot & PROT_X == 0 { NX } else { 0 }
                }
            }
        };
        {
            let mut g = self.gpt.borrow_mut();
            let new = g.is_none();
            let g = g.get_or_insert_with(Gpt::new);
            g.set(vpn << PAGE_SHIFT, leaf);
            if !new && !crate::gpt::always_flush() {
                // Only this page's entry changed, and the fault itself made
                // the processor drop it from the TLB (`whp::self_test` checks).
                g.stale = stale;
            }
        }
        if fault_around() > 1 {
            self.map_around(vpn, write, fault_around());
        }
        true
    }

    /// After a fault on page `vpn`, enter its neighbours in the guest page
    /// tables too: those of the same mapping, in the aligned window of `n`
    /// pages, that need no copying or reading. Where memory is being
    /// written upwards, the pages ahead are allocated (or copied, if they
    /// are copy-on-write) as well, more of them the longer it goes on.
    fn map_around(&self, vpn: u64, write: bool, n: u64) {
        let mut s = self.space.borrow_mut();
        let mut g = self.gpt.borrow_mut();
        let Some(g) = g.as_mut() else { return };
        let Some((start, end, prot, backing)) = s.find(vpn << PAGE_SHIFT).map(|(a, v)| (a, v.end, v.prot, v.backing.clone())) else { return };
        let window = vpn - vpn % n;
        let first = window.max(start >> PAGE_SHIFT);
        let last = (window + n).min(end >> PAGE_SHIFT);
        let filling = write && vpn > start >> PAGE_SHIFT && s.ptes.contains_key(&(vpn - 1));
        // Does this fault continue a run, or (its lower neighbour having been
        // written) start one?
        let private = !matches!(backing, Backing::Shm(..));
        let mut runs = self.runs.get();
        let slot = if write && private { runs.iter().position(|r| r.next == vpn) } else { None };
        let grown = slot.map(|i| runs[i].n * 2);
        let mut fill_end = if filling { last } else { vpn };
        let mut copy_end = vpn;
        if let Some(k) = grown {
            // (Ending on a window's edge.)
            let end = vpn + k.min(fault_ahead());
            fill_end = fill_end.max(end - end % n);
            copy_end = vpn + k.min(cow_ahead());
        } else if filling && s.ptes.get(&(vpn - 1)).is_some_and(|p| !p.shared && !p.cow && p.prot & PROT_W != 0) {
            copy_end = vpn + COW_START.min(cow_ahead());
        }
        let ahead = if matches!(backing, Backing::Anon) { fill_end.max(copy_end) } else { copy_end };
        let last = last.max(ahead.min(end >> PAGE_SHIFT));
        // Where the pages the guest can now write without a fault end.
        let mut next = vpn + 1;
        let (mut filled, mut copied) = (false, false);
        for p in (first..last).filter(|&p| p != vpn) {
            let old = g.get(p << PAGE_SHIFT);
            if old & crate::gpt::P != 0 && (old & crate::gpt::W != 0 || !write) {
                next += (p == next) as u64;
                continue;
            }
            if !s.ptes.contains_key(&p) {
                let at = || (((p << PAGE_SHIFT) - start) >> PAGE_SHIFT) as usize;
                let pte = match &backing {
                    Backing::Anon if p > vpn && p < fill_end && prot & PROT_W != 0 => {
                        filled = true;
                        Pte { page: Page::new(), prot, cow: false, shared: false }
                    }
                    Backing::Anon => continue,
                    Backing::Shm(o, off) => {
                        let Some(page) = o.borrow_mut().at_hand((off >> PAGE_SHIFT) as usize + at()) else { continue };
                        Pte { page, prot, cow: false, shared: true }
                    }
                    Backing::File(o, off) => {
                        let Some(page) = o.borrow_mut().at_hand((off >> PAGE_SHIFT) as usize + at()) else { continue };
                        Pte { page, prot, cow: true, shared: false }
                    }
                };
                s.ptes.insert(p, pte);
                // The host may have cached the page as untouched (zeros).
                self.rtlb[p as usize % TLB].set(EMPTY);
            }
            let pte = s.ptes.get_mut(&p).unwrap();
            if write && pte.cow && pte.prot & PROT_W != 0 && Rc::strong_count(&pte.page) == 1 {
                pte.cow = false; // the other side of the fork is gone: ours alone
            }
            if pte.cow && p > vpn && p < copy_end && pte.prot & PROT_W != 0 {
                pte.page = pte.page.copy();
                pte.cow = false;
                copied = true;
                // The host may have cached the page it was.
                self.rtlb[p as usize % TLB].set(EMPTY);
                self.wtlb[p as usize % TLB].set(EMPTY);
                self.ftlb[p as usize % FTLB].set(NO_FETCH);
            }
            let leaf = pte.leaf();
            next += (p == next && leaf & crate::gpt::W != 0) as u64;
            // (no access at all: leave it to fault)
            if pte.prot != 0 && leaf != old & !crate::gpt::A {
                g.set(p << PAGE_SHIFT, leaf);
            }
        }
        if filled || copied {
            let k = grown.map_or(if copied { COW_START } else { n }, |k| k.min(fault_ahead().max(cow_ahead()).max(1)));
            runs[..=slot.unwrap_or(RUNS - 1)].rotate_right(1);
            runs[0] = Run { next, n: k };
            self.runs.set(runs);
        }
    }

    fn page(&self, vpn: u64) -> PageRef {
        self.space.borrow().ptes[&vpn].page.clone()
    }

    // ------------------------------------------------------------ access

    /// Read `1 << size` bytes, zero-extended.
    #[inline(always)]
    pub fn read(&self, addr: u64, size: u8) -> Result<u64, u64> {
        let a = addr & TAG_MASK;
        let off = a as usize & (PAGE - 1);
        let vpn = a >> PAGE_SHIFT;
        let e = self.rtlb[vpn as usize % TLB].get();
        if e.vpn == vpn && off + (1 << size) <= PAGE {
            let p = unsafe { e.ptr.add(off) };
            return Ok(unsafe {
                match size {
                    0 => *p as u64,
                    1 => (p as *const u16).read_unaligned() as u64,
                    2 => (p as *const u32).read_unaligned() as u64,
                    _ => (p as *const u64).read_unaligned(),
                }
            });
        }
        self.read_slow(addr, size)
    }

    #[cold]
    #[inline(never)]
    fn read_slow(&self, addr: u64, size: u8) -> Result<u64, u64> {
        let mut b = [0u8; 8];
        self.copy_out(addr, &mut b[..1 << size], false)?;
        Ok(u64::from_le_bytes(b))
    }

    /// Put `new` at `addr` if `old` is there, as one step for the program's
    /// threads on other processors too. False if something else was there.
    pub fn swap32(&mut self, addr: u64, old: u32, new: u32) -> Result<bool, u64> {
        let a = addr & TAG_MASK;
        if a % 4 != 0 {
            return Err(addr);
        }
        let p = self.translate(a >> PAGE_SHIFT, Access::Write, false).ok_or(addr)?;
        // SAFETY: aligned, in a page the guest may write.
        let word = unsafe { std::sync::atomic::AtomicU32::from_ptr(p.add(a as usize & (PAGE - 1)) as *mut u32) };
        Ok(word.compare_exchange(old, new, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst).is_ok())
    }

    /// Write the low `1 << size` bytes of `v`.
    #[inline(always)]
    pub fn write(&mut self, addr: u64, size: u8, v: u64) -> Result<(), u64> {
        let a = addr & TAG_MASK;
        let off = a as usize & (PAGE - 1);
        let vpn = a >> PAGE_SHIFT;
        let e = self.wtlb[vpn as usize % TLB].get();
        if e.vpn == vpn && off + (1 << size) <= PAGE {
            let p = unsafe { e.ptr.add(off) };
            unsafe {
                match size {
                    0 => *p = v as u8,
                    1 => (p as *mut u16).write_unaligned(v as u16),
                    2 => (p as *mut u32).write_unaligned(v as u32),
                    _ => (p as *mut u64).write_unaligned(v),
                }
            }
            return Ok(());
        }
        self.write_slow(addr, size, v)
    }

    #[cold]
    #[inline(never)]
    fn write_slow(&mut self, addr: u64, size: u8, v: u64) -> Result<(), u64> {
        self.copy_in(addr, &v.to_le_bytes()[..1 << size], false)
    }

    #[inline(always)]
    pub fn read_u32(&self, addr: u64) -> Result<u32, u64> {
        self.read(addr, 2).map(|v| v as u32)
    }

    fn copy_out(&self, addr: u64, buf: &mut [u8], privileged: bool) -> Result<(), u64> {
        let mut done = 0;
        while done < buf.len() {
            let at = (addr & TAG_MASK) + done as u64;
            let off = at as usize & (PAGE - 1);
            let k = (PAGE - off).min(buf.len() - done);
            let ptr = self.translate(at >> PAGE_SHIFT, Access::Read, privileged).ok_or(addr.wrapping_add(done as u64))?;
            unsafe { std::ptr::copy_nonoverlapping(ptr.add(off), buf[done..].as_mut_ptr(), k) };
            done += k;
        }
        Ok(())
    }

    fn copy_in(&self, addr: u64, data: &[u8], privileged: bool) -> Result<(), u64> {
        let mut done = 0;
        while done < data.len() {
            let at = (addr & TAG_MASK) + done as u64;
            let off = at as usize & (PAGE - 1);
            let k = (PAGE - off).min(data.len() - done);
            let vpn = at >> PAGE_SHIFT;
            self.translate(vpn, Access::Write, privileged).ok_or(addr.wrapping_add(done as u64))?;
            self.page(vpn).write_from(off, &data[done..done + k]);
            done += k;
        }
        Ok(())
    }

    /// Read guest bytes as a syscall does (needs read permission).
    pub fn read_bytes(&self, addr: u64, len: usize) -> Result<Vec<u8>, u64> {
        let mut v = vec![0; len];
        self.copy_out(addr, &mut v, false)?;
        Ok(v)
    }

    /// Write guest bytes as a syscall does (needs write permission).
    pub fn write_bytes(&mut self, addr: u64, data: &[u8]) -> Result<(), u64> {
        self.copy_in(addr, data, false)
    }

    /// Store bytes whatever the permissions, as the kernel itself does when
    /// loading programs or filling read-only buffers (the binder area):
    /// only a mapping is needed.
    pub fn load_bytes(&mut self, addr: u64, data: &[u8]) -> Result<(), u64> {
        self.copy_in(addr, data, true)
    }

    /// The decoded-instruction slot for `pc`, and the instruction itself.
    #[inline(always)]
    pub fn fetch(&self, pc: u64) -> Result<(*mut Op, u32), u64> {
        let vpn = pc >> PAGE_SHIFT;
        let off = pc as usize & (PAGE - 1);
        let f = self.ftlb[vpn as usize % FTLB].get();
        if f.vpn == vpn {
            return Ok(unsafe { (f.ops.add(off / 4), (f.bytes.add(off) as *const u32).read_unaligned()) });
        }
        self.fetch_slow(pc)
    }

    #[cold]
    #[inline(never)]
    fn fetch_slow(&self, pc: u64) -> Result<(*mut Op, u32), u64> {
        let vpn = pc >> PAGE_SHIFT;
        let off = pc as usize & (PAGE - 1);
        self.translate(vpn, Access::Exec, false).ok_or(pc)?;
        let page = self.page(vpn);
        let (ops, new) = page.code();
        if new {
            // Stores to the page must now take the slow path.
            self.wtlb[vpn as usize % TLB].set(EMPTY);
        }
        let f = FetchEntry { vpn, ops, bytes: page.bytes(), jit: page.jit() };
        self.ftlb[vpn as usize % FTLB].set(f);
        Ok(unsafe { (ops.add(off / 4), (f.bytes.add(off) as *const u32).read_unaligned()) })
    }

    /// Like [`Memory::fetch`], plus the page's translated-block table.
    #[inline(always)]
    pub fn fetch_jit(&self, pc: u64) -> Result<(*mut Op, u32, *mut JitPage), u64> {
        let vpn = pc >> PAGE_SHIFT;
        let f = self.ftlb[vpn as usize % FTLB].get();
        if f.vpn != vpn {
            self.fetch_slow(pc)?;
        }
        let f = self.ftlb[vpn as usize % FTLB].get();
        let off = pc as usize & (PAGE - 1);
        Ok(unsafe { (f.ops.add(off / 4), (f.bytes.add(off) as *const u32).read_unaligned(), f.jit) })
    }

    /// Identity of the shared page holding `addr`, plus the offset, for
    /// futexes that work across processes. None for private memory.
    pub fn shared_key(&self, addr: u64) -> Option<(usize, u64)> {
        let vpn = (addr & TAG_MASK) >> PAGE_SHIFT;
        self.translate(vpn, Access::Write, true)?;
        let s = self.space.borrow();
        let p = s.ptes.get(&vpn).filter(|p| p.shared)?;
        Some((Rc::as_ptr(&p.page) as usize, addr & (PAGE as u64 - 1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fault maps its neighbours, and only as its own mapping allows.
    #[test]
    fn fault_around_neighbours() {
        use crate::gpt::{P, W};
        let m = Memory::empty(0x1_0000, 1 << 40);
        let at = |i: u64| 0x10_0000_0000 + i * 4096;
        let entry = |m: &Memory, i: u64| m.gpt.borrow().as_ref().unwrap().get(at(i));
        // A file of three existing pages, mapped at pages 1..9, privately.
        let obj = Shm::new(8 * 4096, "f");
        obj.borrow_mut().write_at(0, &[7; 3 * 4096]);
        m.map_file(at(1), 8 * 4096, PROT_R | PROT_W, obj.clone(), 0);
        assert!(m.guest_fault(at(1), false, false));
        assert!((1..4).all(|i| entry(&m, i) & (P | W) == P), "read-only: copied when written");
        assert_eq!(entry(&m, 4), 0, "not in the file's cache");
        assert_eq!(entry(&m, 0), 0, "outside the mapping");
        assert!(m.guest_fault(at(2), true, false));
        assert_eq!(entry(&m, 2) & W, W);
        assert_eq!(entry(&m, 3) & W, 0, "still the file's own page");
        // Anonymous memory filled upwards is allocated ahead; a lone write isn't.
        m.map_anon(at(32), 32 * 4096, PROT_R | PROT_W);
        assert_eq!(m.read(at(34), 0), Ok(0)); // (cached as zeros)
        assert!(m.guest_fault(at(32), true, false));
        assert_eq!(entry(&m, 33), 0);
        assert!(m.guest_fault(at(33), true, false));
        assert!((32..48).all(|i| entry(&m, i) & W == W));
        assert_eq!(entry(&m, 48), 0, "past the window");
        unsafe { *crate::frames::host(entry(&m, 34) & 0x000f_ffff_ffff_f000) = 9 };
        assert_eq!(m.read(at(34), 0), Ok(9), "the host sees the guest's write");
        // After fork everything is copy-on-write again, on both sides.
        let c = m.fork();
        assert!(m.guest_fault(at(33), true, false));
        assert_eq!(entry(&m, 34) & W, 0);
        drop(c);
        assert!(m.guest_fault(at(35), true, false));
        assert_eq!(entry(&m, 34) & W, W, "the only owner again");
        // Protection holds for neighbours.
        assert!(m.protect(at(34), 4096, 0));
        assert!(m.guest_fault(at(36), true, false));
        assert_eq!(entry(&m, 34), 0);
    }

    /// Access page `at` as the guest would: through its page tables,
    /// faulting if they don't allow it. Returns its byte 0's address, and
    /// counts the fault.
    fn guest(m: &Memory, at: u64, write: bool, faults: &mut u32) -> *mut u8 {
        use crate::gpt::{P, W};
        let need = if write { P | W } else { P };
        let entry = || m.gpt.borrow().as_ref().map_or(0, |g| g.get(at));
        if entry() & need != need {
            *faults += 1;
            assert!(m.guest_fault(at, write, false), "{at:#x}");
        }
        assert_eq!(entry() & need, need);
        m.gpt.borrow_mut().as_mut().unwrap().mark_used(at);
        crate::frames::host(entry() & 0x000f_ffff_ffff_f000)
    }

    /// A child starts with its parent's page table entries, read-only where
    /// pages are private.
    #[test]
    fn fork_copies_page_tables() {
        let m = Memory::empty(0x1_0000, 1 << 40);
        let at = |i: u64| 0x10_0000_0000 + i * 4096;
        m.map_anon(at(0), 64 * 4096, PROT_R | PROT_W);
        m.map_shared(at(64), 16 * 4096, PROT_R | PROT_W, Shm::new(16 * 4096, "s"), 0);
        m.map_anon(at(1000), 4096, PROT_R | PROT_W);
        let mut n = 0;
        for i in (0..80).chain([1000]) {
            unsafe { *guest(&m, at(i), true, &mut n) = i as u8 };
        }
        m.unmap(at(1000), 4096);
        m.gpt.borrow_mut().as_mut().unwrap().stale = false;
        let c = m.fork();
        assert!(m.gpt.borrow().as_ref().unwrap().stale, "writable entries went");
        assert!(c.gpt.borrow().as_ref().unwrap().stale, "its root may be a reused frame");
        // Reading what the parent had takes no fault, nor writing what's shared.
        let mut n = 0;
        for i in 0..80 {
            assert_eq!(unsafe { *guest(&c, at(i), false, &mut n) }, i as u8);
        }
        for i in 64..80 {
            unsafe { *guest(&c, at(i), true, &mut n) = 200 };
            assert_eq!(unsafe { *guest(&m, at(i), true, &mut n) }, 200);
        }
        assert_eq!(n, 0);
        assert!(!c.guest_fault(at(1000), false, false), "unmapped before the fork");
        // Private pages are copied when written, by either side.
        unsafe { *guest(&c, at(5), true, &mut n) = 100 };
        unsafe { *guest(&m, at(9), true, &mut n) = 101 };
        assert_eq!(n, 2);
        assert_eq!(unsafe { (*guest(&m, at(5), false, &mut n), *guest(&c, at(9), false, &mut n)) }, (5, 9));
        // Each side's tables are its own.
        c.unmap(at(0), 4096);
        assert!(!c.guest_fault(at(0), false, false));
        assert_eq!(unsafe { *guest(&m, at(0), false, &mut n) }, 0);
        drop(m);
        assert_eq!(unsafe { *guest(&c, at(9), false, &mut n) }, 9);
        assert_eq!(n, 2);
    }

    /// The TLB is flushed when it may hold an entry that changed, and only then.
    #[test]
    fn flushes_only_used_entries() {
        let m = Memory::empty(0x1_0000, 1 << 40);
        let at = |i: u64| 0x10_0000_0000 + i * 4096;
        let stale = || std::mem::take(&mut m.gpt.borrow_mut().as_mut().unwrap().stale);
        m.map_anon(at(0), 16 * 4096, PROT_R | PROT_W);
        let mut n = 0;
        // Zeros, then written: the fault dropped the old entry.
        guest(&m, at(0), false, &mut n);
        stale();
        guest(&m, at(0), true, &mut n);
        assert!(!stale());
        // The host writing a page the guest has read as zeros: no fault did.
        guest(&m, at(5), false, &mut n);
        m.translate(at(5) >> 12, Access::Write, false).unwrap();
        assert!(stale());
        // Entered beside a fault, never used: may go without a flush.
        guest(&m, at(1), true, &mut n);
        assert!(m.gpt.borrow().as_ref().unwrap().get(at(2)) != 0);
        m.unmap(at(2), 4096);
        assert!(!stale());
        // Used, then given back its write permission: still used.
        guest(&m, at(3), true, &mut n);
        let c = m.fork();
        assert!(stale());
        drop(c);
        guest(&m, at(4), true, &mut n);
        assert!(m.gpt.borrow().as_ref().unwrap().get(at(3)) & crate::gpt::W != 0);
        stale();
        m.unmap(at(3), 4096);
        assert!(stale());
    }

    /// Memory filled upwards takes fewer faults the longer it goes on, and
    /// stays inside its mapping.
    #[test]
    fn faults_run_ahead_of_writes() {
        let m = Memory::empty(0x1_0000, 1 << 40);
        let at = |i: u64| 0x10_0000_0000 + i * 4096;
        // Two runs side by side; pages 512.. are a guard.
        m.map_anon(at(0), 1024 * 4096, PROT_R | PROT_W);
        m.map_anon(at(2048), 512 * 4096, PROT_R | PROT_W);
        assert!(m.protect(at(512), 4096, 0));
        let mut n = 0;
        for i in 0..512 {
            for base in [0, 2048] {
                let p = guest(&m, at(base + i), true, &mut n);
                assert_eq!(unsafe { std::ptr::replace(p, i as u8) }, 0);
            }
        }
        assert!(n <= 2 * 12, "{n} faults (a window each: 66)");
        assert_eq!(m.resident_pages(), 1024);
        assert!(!m.guest_fault(at(512), true, false), "the guard holds");
        assert!((0..512).all(|i| m.read(at(i), 0) == Ok(i as u64 & 0xff)));
        // Writes far apart allocate nothing else.
        for i in 0..10 {
            guest(&m, at(520 + 32 * i), true, &mut n);
        }
        assert_eq!(m.resident_pages(), 1034);
    }

    /// Copy-on-write pages written upwards are copied ahead; others aren't.
    #[test]
    fn copies_run_ahead_of_writes() {
        let m = Memory::empty(0x1_0000, 1 << 40);
        let at = |i: u64| 0x10_0000_0000 + i * 4096;
        let obj = Shm::new(0, "f");
        for i in 0..128 {
            obj.borrow_mut().write_at(i * 4096, &[i as u8; 4096]);
        }
        m.map_file(at(0), 128 * 4096, PROT_R | PROT_W, obj.clone(), 0);
        assert!(m.protect(at(100), 28 * 4096, PROT_R));
        let mut n = 0;
        for i in 0..100 {
            assert_eq!(m.read(at(i), 0), Ok(i)); // (the host caches the file's page)
            unsafe {
                let p = guest(&m, at(i), true, &mut n);
                assert_eq!(*p.add(1), i as u8);
                *p = 255;
            }
            assert_eq!(m.read(at(i), 0), Ok(255));
        }
        assert!(n <= 8, "{n} faults (one a page: 100)");
        let mut b = [0];
        for i in 0..128 {
            obj.borrow().read_at(i * 4096, &mut b);
            assert_eq!(b[0], i as u8, "the file is as it was");
        }
        assert!(!m.guest_fault(at(100), true, false), "read-only");
        // After fork: one write copies one page.
        let c = m.fork();
        let own = |i: u64| Rc::strong_count(&c.page(i + (at(0) >> 12))) == 2;
        n = 0;
        guest(&c, at(50), true, &mut n);
        assert!(own(50) && !own(49) && !own(51));
        // A second next to it starts a run.
        guest(&c, at(51), true, &mut n);
        assert!(own(54) && !own(55));
        unsafe { *guest(&c, at(52), true, &mut n) = 1 };
        assert_eq!(n, 2);
        assert_eq!(m.read(at(52), 0), Ok(255));
    }

    #[test]
    fn demand_paging_cow_and_protection() {
        let mut m = Memory::empty(0x1_0000, 1 << 40);
        // A huge reservation costs nothing until written.
        m.map_anon(0x10_0000_0000, 8 << 30, PROT_R | PROT_W);
        assert_eq!(m.read(0x10_8000_0000, 3), Ok(0));
        assert_eq!(m.resident_pages(), 0);
        m.write(0x10_8000_0000, 3, 0x1122_3344_5566_7788).unwrap();
        assert_eq!(m.resident_pages(), 1);
        assert_eq!(m.read(0x10_8000_0004, 2), Ok(0x1122_3344));
        // A store spanning two pages.
        m.write(0x10_8000_0ffc, 3, u64::MAX).unwrap();
        assert_eq!(m.read(0x10_8000_1000, 2), Ok(0xffff_ffff));
        // Unmapped and read-only memory fault.
        assert!(m.read(0x20_0000_0000, 0).is_err());
        assert!(m.protect(0x10_8000_0000, 4096, PROT_R));
        assert!(m.write(0x10_8000_0000, 0, 1).is_err());
        assert_eq!(m.read(0x10_8000_0000, 0), Ok(0x88));
        assert!(m.load_bytes(0x10_8000_0000, &[0x88]).is_ok(), "the kernel may write anyway");
        assert!(m.protect(0x10_8000_0000, 4096, PROT_R | PROT_W));
        assert!(!m.protect(0x0fff_ffff_f000, 8192, PROT_R), "partly unmapped");

        // fork: copy-on-write in both directions.
        let mut c = m.fork();
        c.write(0x10_8000_0000, 0, 0xaa).unwrap();
        assert_eq!(m.read(0x10_8000_0000, 0), Ok(0x88));
        m.write(0x10_8000_0001, 0, 0xbb).unwrap();
        assert_eq!(c.read(0x10_8000_0001, 0), Ok(0x77));
        assert_eq!(c.read(0x10_8000_0000, 0), Ok(0xaa));

        // Shared memory: one page, seen by both.
        let obj = Shm::new(8192, "t");
        m.map_shared(0x30_0000_0000, 8192, PROT_R | PROT_W, obj.clone(), 0);
        let mut c = m.fork();
        c.write(0x30_0000_1000, 2, 0xdead_beef).unwrap();
        assert_eq!(m.read(0x30_0000_1000, 2), Ok(0xdead_beef));
        let mut buf = [0u8; 4];
        obj.borrow().read_at(4096, &mut buf);
        assert_eq!(u32::from_le_bytes(buf), 0xdead_beef);
        obj.borrow_mut().write_at(4100, &[7]);
        assert_eq!(c.read(0x30_0000_1004, 0), Ok(7));
        assert!(m.shared_key(0x30_0000_1000).is_some() && m.shared_key(0x30_0000_1000) == c.shared_key(0x30_0000_1000));
        assert!(m.shared_key(0x10_8000_0000).is_none());
        // Tagged pointers.
        assert_eq!(m.read(0xb400_0030_0000_1000, 2), Ok(0xdead_beef));
        // Unmapping splits mappings.
        m.unmap(0x10_8000_0000, 4096);
        assert!(m.read(0x10_8000_0000, 0).is_err());
        assert_eq!(m.read(0x10_8000_1000, 2), Ok(0xffff_ffff));
        assert_eq!(m.prot_at(0x10_8000_1000), Some(PROT_R | PROT_W));
        // mremap's move keeps contents.
        m.remap(0x10_8000_1000, 4096, 0x50_0000_0000);
        assert_eq!(m.read(0x50_0000_0000, 2), Ok(0xffff_ffff));
        assert!(m.read(0x10_8000_1000, 0).is_err());
        // MREMAP_DONTUNMAP leaves the old place mapped, and empty.
        m.remap_keep(0x50_0000_0000, 4096, 0x60_0000_0000);
        assert_eq!((m.read(0x60_0000_0000, 2), m.read(0x50_0000_0000, 2)), (Ok(0xffff_ffff), Ok(0)));
        m.write(0x50_0000_0000, 2, 5).unwrap();
        assert_eq!(m.read(0x60_0000_0000, 2), Ok(0xffff_ffff));
        // madvise(DONTNEED) zeroes private pages.
        m.discard(0x50_0000_0000, 4096);
        assert_eq!(m.read(0x50_0000_0000, 2), Ok(0));
    }

    #[test]
    fn code_pages_track_writes() {
        let mut m = Memory::new(0x1_0000, 0x4000);
        m.load_bytes(0x1_0000, &0xd503_201fu32.to_le_bytes()).unwrap(); // nop
        let (slot, insn) = m.fetch(0x1_0000).unwrap();
        assert_eq!(insn, 0xd503_201f);
        unsafe { *slot = Op::Nop };
        // A store to the page drops the decoded instruction.
        m.write(0x1_0000, 2, 0xd65f_03c0).unwrap(); // ret
        let (slot, insn) = m.fetch(0x1_0000).unwrap();
        assert_eq!(insn, 0xd65f_03c0);
        assert!(matches!(unsafe { *slot }, Op::Undecoded));
        // Not executable: no fetch.
        assert!(m.protect(0x1_0000, 4096, PROT_R | PROT_W));
        assert!(m.fetch(0x1_0000).is_err());
    }
}
