//! Guest page tables: the x86-64 4-level tables a hypervisor walks for one
//! address space (see [`crate::hv`]).
//!
//! They are a cache of [`crate::memory::Memory`]'s own page table: filled
//! on guest page faults (the page and its neighbours), cleared wherever the memory
//! model changes a translation (unmap, mprotect, copy-on-write). `fork`
//! makes private pages read-only and gives the child a copy. A
//! cleared or changed entry sets [`Gpt::stale`]: the hypervisor's TLB
//! must be flushed before the guest runs again. (Setting CR3 costs about as
//! much as a page fault.) An entry the processor never used needs no flush:
//! it sets [`A`] in an entry before the TLB may hold it.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use crate::frames;

pub const P: u64 = 1;
pub const W: u64 = 2;
pub const U: u64 = 4;
pub const NX: u64 = 1 << 63;
/// Accessed: set by the processor when it first uses the entry.
pub const A: u64 = 1 << 5;
/// (Ignored by the processor.) A page of a shared mapping: `fork` leaves it
/// writable.
pub const SHARED: u64 = 1 << 9;
const ADDR: u64 = 0x000f_ffff_ffff_f000;

pub struct Gpt {
    /// The top table (PML4): host address and guest-physical address (CR3).
    root: (*mut u8, u64),
    /// Every table, for freeing.
    tables: Vec<(*mut u8, u64)>,
    /// Entries the TLB may hold were removed or changed since the last flush.
    pub stale: bool,
    /// Which state of the entries this is, among all tables ever made: a
    /// processor whose TLB was last flushed for another one must flush.
    pub generation: u64,
    /// A page that was in use went, or moved to another frame. (The
    /// processor whose fault did that forgets the old one, others don't.)
    pub moved: bool,
    /// The one page that did, and its frame: it may come back.
    gone: Option<(u64, u64)>,
    /// The generation since which no processor may use what its TLB held
    /// before.
    pub down: u64,
    /// Goes with the tables: whoever left them in the processor can tell
    /// whether they are still there.
    pub alive: std::rc::Rc<()>,
}

/// `HF_FAULT_FLUSH=1`: flush the TLB after any present entry changes, used
/// or not, and after faults that replace their own page.
pub fn always_flush() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("HF_FAULT_FLUSH").is_ok_and(|v| v == "1"))
}

/// Might the TLB hold this present entry?
fn used(e: u64) -> bool {
    e & A != 0 || always_flush()
}

fn entry(t: *mut u8, i: u64) -> *mut u64 {
    unsafe { (t as *mut u64).add(i as usize) }
}

impl Default for Gpt {
    fn default() -> Self {
        Self::new()
    }
}

fn next_generation() -> u64 {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    LAST.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

impl Gpt {
    /// The entries' state now, with every change so far in it.
    pub fn settle(&mut self) -> u64 {
        let moved = std::mem::take(&mut self.moved) && crate::hv::cpus() > 1;
        if std::mem::take(&mut self.stale) || moved {
            self.generation = next_generation();
            self.down = self.generation;
        }
        self.generation
    }

    /// Processors other than the one that just faulted must flush.
    pub fn bump(&mut self) -> u64 {
        self.generation = next_generation();
        if std::mem::take(&mut self.moved) {
            self.down = self.generation;
        }
        self.generation
    }

    pub fn new() -> Gpt {
        let root = frames::alloc(true);
        // (Stale: the frame may have been the root of tables now gone, whose
        // translations the TLB still holds.)
        Gpt { root, tables: vec![root], stale: true, generation: next_generation(), moved: false, gone: None, down: 0, alive: Default::default() }
    }

    /// The value for CR3.
    pub fn cr3(&self) -> u64 {
        self.root.1
    }

    /// Set the 4 KiB entry for `va` (`leaf`: frame address | flags).
    pub fn set(&mut self, va: u64, leaf: u64) {
        let mut t = self.root.0;
        for level in (1..4).rev() {
            let e = entry(t, (va >> (12 + 9 * level)) & 0x1ff);
            let v = unsafe { *e };
            t = if v & P != 0 {
                frames::host(v & ADDR)
            } else {
                let n = frames::alloc(true);
                self.tables.push(n);
                // Upper levels allow everything; the leaf decides.
                unsafe { *e = n.1 | P | W | U };
                n.0
            };
        }
        let e = entry(t, (va >> 12) & 0x1ff);
        // (A processor may be marking it used right now.)
        let e = unsafe { AtomicU64::from_ptr(e) };
        let old = e
            .try_update(Relaxed, Relaxed, |old| {
                // The same page: the TLB may go on holding it.
                Some(if old & P != 0 && old & ADDR == leaf & ADDR { leaf | old & A } else { leaf })
            })
            .unwrap();
        if old & P != 0 && used(old) && (old ^ leaf) & (ADDR | W | NX) != 0 {
            // (Even if the page only gained permissions: the guest would
            // still fault on what the TLB holds.)
            self.stale = true;
            self.moved |= (old ^ leaf) & ADDR != 0;
        }
        if self.moved && self.gone == Some((va & !0xfff, leaf & ADDR)) {
            // Cleared and entered again: whoever holds the old entry has
            // the right frame.
            self.moved = false;
        }
        self.gone = None;
    }

    /// The 4 KiB entry for `va` (0 if there is none).
    pub fn get(&self, va: u64) -> u64 {
        let mut t = self.root.0;
        for level in (1..4).rev() {
            let v = unsafe { *entry(t, (va >> (12 + 9 * level)) & 0x1ff) };
            if v & P == 0 {
                return 0;
            }
            t = frames::host(v & ADDR);
        }
        unsafe { *entry(t, (va >> 12) & 0x1ff) }
    }

    /// Drop the entries for `[start, end)` (page-aligned), looking only at
    /// tables that exist.
    pub fn clear(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        let (mut any, mut last) = (false, 0);
        Self::walk(self.root.0, 3, 0, start, end, &mut |e| unsafe {
            let old = AtomicU64::from_ptr(e).swap(0, Relaxed);
            if used(old) {
                (any, last) = (true, old);
            }
        });
        if any {
            self.gone = (!self.moved && end - start == 0x1000).then_some((start, last & ADDR));
            self.stale = true;
            self.moved = true;
        }
    }

    /// Make entries read-only (after `fork`, private pages are
    /// copy-on-write), except shared pages' if `keep_shared`.
    pub fn protect_all(&mut self, keep_shared: bool) {
        let mut any = false;
        // (The upper half has only HyperFluid's own pages: see `hv`.)
        Self::walk(self.root.0, 3, 0, 0, 1 << 47, &mut |e| unsafe {
            if *e & W != 0 && !(keep_shared && *e & SHARED != 0) {
                any |= used(AtomicU64::from_ptr(e).fetch_and(!W, Relaxed));
            }
        });
        self.stale |= any;
    }

    /// Tables with the same entries, for a `fork`'s child (which holds the
    /// same pages), none of them used yet.
    pub fn duplicate(&self) -> Gpt {
        let mut g = Gpt::new();
        let root = g.root.0;
        Self::copy_table(self.root.0, root, 3, &mut g.tables);
        g
    }

    /// Copy table `from` (at `level`) and all below it to `to`; true if it
    /// has any leaf entry.
    fn copy_table(from: *mut u8, to: *mut u8, level: u32, tables: &mut Vec<(*mut u8, u64)>) -> bool {
        if level == 0 {
            let mut any = 0;
            for i in 0..512 {
                let v = unsafe { *entry(from, i) } & !A;
                unsafe { *entry(to, i) = v };
                any |= v;
            }
            return any != 0;
        }
        let mut any = false;
        for i in 0..512 {
            let v = unsafe { *entry(from, i) };
            let mut new = 0;
            if v & P != 0 {
                let t = frames::alloc(level > 1); // (last-level tables are overwritten whole)
                if Self::copy_table(frames::host(v & ADDR), t.0, level - 1, tables) {
                    tables.push(t);
                    new = t.1 | P | W | U;
                    any = true;
                } else {
                    frames::free(t.0, t.1); // everything in it was unmapped
                }
            }
            unsafe { *entry(to, i) = new };
        }
        any
    }

    /// Apply `f` to present leaf entries in `[start, end)` under table `t`
    /// (at `level`, covering addresses from `base`).
    fn walk(t: *mut u8, level: u32, base: u64, start: u64, end: u64, f: &mut dyn FnMut(*mut u64)) {
        let span = 1u64 << (12 + 9 * level);
        let first = start.saturating_sub(base) / span;
        let last = ((end - 1).saturating_sub(base) / span).min(511);
        for i in first..=last {
            let at = base + i * span;
            if at >= end || at + span <= start {
                continue;
            }
            let e = entry(t, i);
            let v = unsafe { *e };
            if v & P == 0 {
                continue;
            }
            if level == 0 {
                f(e);
            } else {
                Self::walk(frames::host(v & ADDR), level - 1, at, start, end, f);
            }
        }
    }

    /// What the processor does when it uses the entry for `va`.
    #[cfg(test)]
    pub fn mark_used(&mut self, va: u64) {
        let leaf = self.get(va);
        assert!(leaf & P != 0);
        let mut t = self.root.0;
        for level in (1..4).rev() {
            t = frames::host(unsafe { *entry(t, (va >> (12 + 9 * level)) & 0x1ff) } & ADDR);
        }
        unsafe { *entry(t, (va >> 12) & 0x1ff) = leaf | A };
    }
}

impl Drop for Gpt {
    fn drop(&mut self) {
        for &(p, gpa) in &self.tables {
            frames::free(p, gpa);
        }
    }
}
