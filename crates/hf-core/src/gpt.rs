//! Guest page tables: the x86-64 4-level tables a hypervisor walks for one
//! address space (see [`crate::hv`]).
//!
//! They are a cache of [`crate::memory::Memory`]'s own page table: filled
//! on guest page faults (the page and its neighbours), cleared wherever the memory
//! model changes a translation (unmap, mprotect, copy-on-write, fork). A
//! cleared or downgraded entry sets [`Gpt::stale`]: the hypervisor's TLB
//! must be flushed before the guest runs again.

use crate::frames;

pub const P: u64 = 1;
pub const W: u64 = 2;
pub const U: u64 = 4;
pub const NX: u64 = 1 << 63;
const ADDR: u64 = 0x000f_ffff_ffff_f000;

pub struct Gpt {
    /// The top table (PML4): host address and guest-physical address (CR3).
    root: (*mut u8, u64),
    /// Every table, for freeing.
    tables: Vec<(*mut u8, u64)>,
    /// Entries were removed or lost permissions since the last flush.
    pub stale: bool,
}

fn entry(t: *mut u8, i: u64) -> *mut u64 {
    unsafe { (t as *mut u64).add(i as usize) }
}

impl Default for Gpt {
    fn default() -> Self {
        Self::new()
    }
}

impl Gpt {
    pub fn new() -> Gpt {
        let root = frames::alloc(true);
        Gpt { root, tables: vec![root], stale: false }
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
        let old = unsafe { *e };
        if old & P != 0 && (old & ADDR != leaf & ADDR || (old & W != 0 && leaf & W == 0) || (old & NX == 0 && leaf & NX != 0)) {
            self.stale = true;
        }
        unsafe { *e = leaf };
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
        if Self::walk(self.root.0, 3, 0, start, end, &mut |e| unsafe { *e = 0 }) {
            self.stale = true;
        }
    }

    /// Make every entry read-only (after `fork`, private pages are
    /// copy-on-write).
    pub fn protect_all(&mut self) {
        if Self::walk(self.root.0, 3, 0, 0, 1 << 48, &mut |e| unsafe { *e &= !W }) {
            self.stale = true;
        }
    }

    /// Apply `f` to present leaf entries in `[start, end)` under table `t`
    /// (at `level`, covering addresses from `base`); true if any.
    fn walk(t: *mut u8, level: u32, base: u64, start: u64, end: u64, f: &mut dyn FnMut(*mut u64)) -> bool {
        let span = 1u64 << (12 + 9 * level);
        let mut any = false;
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
                any = true;
            } else {
                any |= Self::walk(frames::host(v & ADDR), level - 1, at, start, end, f);
            }
        }
        any
    }
}

impl Drop for Gpt {
    fn drop(&mut self) {
        for &(p, gpa) in &self.tables {
            frames::free(p, gpa);
        }
    }
}
