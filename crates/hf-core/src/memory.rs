//! Guest physical memory: one flat, little-endian RAM region.
//!
//! Accesses return `Err(addr)` with the faulting address when out of range;
//! the machine turns that into a [`crate::Fault`] carrying the PC.
//!
//! RAM is allocated zeroed, so the host only commits pages the guest touches.
//! Written pages are tracked so [`Memory::fork`] copies just those (a cheap
//! stand-in for copy-on-write until there is an MMU).
//!
//! # Shared memory
//!
//! Memory shared between processes (`memfd`, ashmem, `MAP_SHARED`) lives in
//! a [`Shm`] object; each process maps a window of it into its own flat
//! RAM. Only one process runs at a time, so the copies are kept coherent by
//! syncing when the running process changes (and around syscalls that touch
//! the object): [`Memory::sync_out`] publishes the pages the process wrote,
//! [`Memory::sync_in`] pulls pages others changed. Per-page generation
//! numbers keep both proportional to what changed.

use std::cell::RefCell;
use std::rc::Rc;

const PAGE_SHIFT: u32 = 12;
/// Address bits that select memory (the top byte is ignored).
pub const TAG_MASK: u64 = 0x00ff_ffff_ffff_ffff;
const PAGE: usize = 1 << PAGE_SHIFT;

/// A shared memory object: the contents of a memfd or ashmem region, or of
/// a `MAP_SHARED | MAP_ANONYMOUS` mapping.
#[derive(Default)]
pub struct Shm {
    data: Vec<u8>,
    /// Per page: the `clock` value of its last change.
    gen: Vec<u64>,
    clock: u64,
    /// `F_SEAL_*` bits (memfd).
    pub seals: u32,
    /// ashmem name / size-setting state.
    pub name: String,
}

pub type ShmRef = Rc<RefCell<Shm>>;

impl Shm {
    pub fn new(len: usize, name: &str) -> ShmRef {
        let mut s = Shm { name: name.into(), ..Default::default() };
        s.set_len(len);
        Rc::new(RefCell::new(s))
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Grow (zero-filled) or shrink.
    pub fn set_len(&mut self, len: usize) {
        let old = self.data.len();
        self.data.resize(len, 0);
        self.gen.resize(len.div_ceil(PAGE), 0);
        if len > old {
            self.bump(old, len);
        } else if !len.is_multiple_of(PAGE) {
            self.bump(len - 1, len); // the (now partial) last page changed
        }
    }

    fn bump(&mut self, lo: usize, hi: usize) {
        self.clock += 1;
        for p in lo / PAGE..hi.div_ceil(PAGE).min(self.gen.len()) {
            self.gen[p] = self.clock;
        }
    }

    pub fn read_at(&self, off: usize, buf: &mut [u8]) -> usize {
        let n = buf.len().min(self.data.len().saturating_sub(off));
        buf[..n].copy_from_slice(&self.data[off..off + n]);
        n
    }

    /// Write, growing the object as needed.
    pub fn write_at(&mut self, off: usize, data: &[u8]) {
        let end = off + data.len();
        if end > self.data.len() {
            self.set_len(end);
        }
        self.data[off..end].copy_from_slice(data);
        self.bump(off, end);
    }
}

/// A window of a [`Shm`] mapped at `addr` in one process.
struct ShmMap {
    addr: u64,
    len: u64,
    obj: ShmRef,
    off: u64,
    /// Per page of the window: the object generation last copied in or out.
    seen: Vec<u64>,
}

impl ShmMap {
    fn slice(&self, lo: u64, hi: u64) -> ShmMap {
        let (a, b) = (((lo - self.addr) >> PAGE_SHIFT) as usize, ((hi - self.addr) >> PAGE_SHIFT) as usize);
        ShmMap { addr: lo, len: hi - lo, obj: self.obj.clone(), off: self.off + (lo - self.addr), seen: self.seen[a..b].to_vec() }
    }
}

pub struct Memory {
    base: u64,
    data: Vec<u8>,
    /// One flag per 4 KiB page: set once the page has been written (for
    /// shared pages: since the last [`Memory::sync_out`]).
    touched: Vec<bool>,
    shared: Vec<ShmMap>,
}

impl Memory {
    pub fn new(base: u64, size: usize) -> Self {
        Self { base, data: vec![0; size], touched: vec![false; size.div_ceil(1 << PAGE_SHIFT)], shared: Vec::new() }
    }

    pub fn has_shared(&self) -> bool {
        !self.shared.is_empty()
    }

    /// Map `len` bytes of `obj` from `off` at `addr` (page-aligned), replacing
    /// any shared mapping there. Call [`Memory::sync_in`] to fill it.
    pub fn map_shared(&mut self, addr: u64, len: u64, obj: ShmRef, off: u64) {
        self.unmap_shared(addr, len);
        // Its old contents are not writes to the object.
        let first = ((addr - self.base) >> PAGE_SHIFT) as usize;
        for t in &mut self.touched[first..first + (len >> PAGE_SHIFT) as usize] {
            *t = false;
        }
        self.shared.push(ShmMap { addr, len, obj, off, seen: vec![0; (len >> PAGE_SHIFT) as usize] });
    }

    /// Drop shared mappings in `[addr, addr + len)`, publishing their last
    /// writes first. The pages stay as private copies.
    pub fn unmap_shared(&mut self, addr: u64, len: u64) {
        let end = addr + len;
        if !self.shared.iter().any(|m| addr < m.addr + m.len && m.addr < end) {
            return;
        }
        self.sync_out();
        let mut keep = Vec::new();
        for m in self.shared.drain(..) {
            let (lo, hi) = (m.addr, m.addr + m.len);
            if end <= lo || addr >= hi {
                keep.push(m);
                continue;
            }
            // The unmapped part becomes private memory that may hold data.
            let (a, b) = (addr.max(lo), end.min(hi));
            for t in &mut self.touched[((a - self.base) >> PAGE_SHIFT) as usize..((b - self.base) >> PAGE_SHIFT) as usize] {
                *t = true;
            }
            if lo < addr {
                keep.push(m.slice(lo, addr));
            }
            if end < hi {
                keep.push(m.slice(end, hi));
            }
        }
        self.shared = keep;
    }

    /// Identity of the shared page holding `addr` (object, offset), for
    /// futexes that work across processes.
    pub fn shared_key(&self, addr: u64) -> Option<(usize, u64)> {
        let m = self.shared.iter().rev().find(|m| addr >= m.addr && addr < m.addr + m.len)?;
        Some((Rc::as_ptr(&m.obj) as usize, m.off + (addr - m.addr)))
    }

    /// Publish the shared pages this process wrote since the last sync.
    pub fn sync_out(&mut self) {
        let (base, data, touched) = (self.base, &self.data, &mut self.touched);
        for m in &mut self.shared {
            let mut o = m.obj.borrow_mut();
            for (p, seen) in m.seen.iter_mut().enumerate() {
                let off = m.off as usize + p * PAGE;
                if off >= o.data.len() {
                    break;
                }
                let i = (m.addr - base) as usize + p * PAGE;
                if !std::mem::take(&mut touched[i >> PAGE_SHIFT]) {
                    continue;
                }
                let n = PAGE.min(o.data.len() - off);
                if data[i..i + n] != o.data[off..off + n] {
                    o.data[off..off + n].copy_from_slice(&data[i..i + n]);
                    o.bump(off, off + n);
                    *seen = o.clock;
                }
            }
        }
    }

    /// Pull shared pages others changed; returns the (addr, len) ranges
    /// rewritten (for instruction-cache invalidation).
    pub fn sync_in(&mut self) -> Vec<(u64, usize)> {
        let mut changed = Vec::new();
        let (base, data) = (self.base, &mut self.data);
        for m in &mut self.shared {
            let o = m.obj.borrow();
            for (p, seen) in m.seen.iter_mut().enumerate() {
                let off = m.off as usize + p * PAGE;
                if off >= o.data.len() {
                    break;
                }
                let g = o.gen[off / PAGE];
                if g != *seen {
                    let i = (m.addr - base) as usize + p * PAGE;
                    let n = PAGE.min(o.data.len() - off);
                    data[i..i + n].copy_from_slice(&o.data[off..off + n]);
                    *seen = g;
                    changed.push((m.addr + (p * PAGE) as u64, n));
                }
            }
        }
        changed
    }

    pub fn base(&self) -> u64 {
        self.base
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Copy for `fork`: only pages that were ever written are copied.
    /// Shared mappings stay shared (the child fills them on its first sync).
    pub fn fork(&self) -> Memory {
        let mut m = Memory::new(self.base, self.data.len());
        m.shared = self.shared.iter().map(|s| ShmMap { seen: vec![0; s.seen.len()], obj: s.obj.clone(), ..*s }).collect();
        let page = 1usize << PAGE_SHIFT;
        for (i, &t) in self.touched.iter().enumerate() {
            if t {
                let lo = i * page;
                let hi = (lo + page).min(self.data.len());
                m.data[lo..hi].copy_from_slice(&self.data[lo..hi]);
                m.touched[i] = true;
            }
        }
        m
    }

    #[inline(always)]
    fn index(&self, addr: u64, len: usize) -> Result<usize, u64> {
        // Top Byte Ignore (on for user space in Linux): bits 63..56 are a
        // tag, not part of the address. Android tags heap pointers.
        let off = (addr & TAG_MASK).wrapping_sub(self.base);
        if self.data.len() >= len && off <= (self.data.len() - len) as u64 {
            Ok(off as usize)
        } else {
            Err(addr)
        }
    }

    #[inline(always)]
    fn touch(&mut self, i: usize, len: usize) {
        let first = i >> PAGE_SHIFT;
        let last = (i + len.max(1) - 1) >> PAGE_SHIFT;
        self.touched[first] = true;
        if last != first {
            for t in &mut self.touched[first..=last] {
                *t = true;
            }
        }
    }

    /// Zero `[addr, addr + len)`. Pages never written are zero already, so
    /// only written ones are cleared (a huge `PROT_NONE` reservation costs
    /// nothing). Returns the ranges cleared.
    pub fn zero(&mut self, addr: u64, len: u64) -> Result<Vec<(u64, usize)>, u64> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let i = self.index(addr, len as usize)?;
        let end = i + len as usize;
        let mut cleared = Vec::new();
        let mut p = i;
        while p < end {
            let page = p >> PAGE_SHIFT;
            let stop = ((page + 1) << PAGE_SHIFT).min(end);
            if self.touched[page] {
                self.data[p..stop].fill(0);
                cleared.push((self.base + p as u64, stop - p));
                // A whole page cleared is all zeros again.
                if p & (PAGE - 1) == 0 && stop & (PAGE - 1) == 0 {
                    self.touched[page] = false;
                }
            }
            p = stop;
        }
        Ok(cleared)
    }

    pub fn slice(&self, addr: u64, len: usize) -> Result<&[u8], u64> {
        let i = self.index(addr, len)?;
        Ok(&self.data[i..i + len])
    }

    pub fn load_bytes(&mut self, addr: u64, bytes: &[u8]) -> Result<(), u64> {
        let i = self.index(addr, bytes.len())?;
        self.data[i..i + bytes.len()].copy_from_slice(bytes);
        if !bytes.is_empty() {
            self.touch(i, bytes.len());
        }
        Ok(())
    }

    /// Read `1 << size` bytes, zero-extended.
    #[inline(always)]
    pub fn read(&self, addr: u64, size: u8) -> Result<u64, u64> {
        let n = 1usize << size;
        let i = self.index(addr, n)?;
        let d = &self.data[i..i + n];
        Ok(match size {
            0 => d[0] as u64,
            1 => u16::from_le_bytes([d[0], d[1]]) as u64,
            2 => u32::from_le_bytes(d.try_into().unwrap()) as u64,
            _ => u64::from_le_bytes(d.try_into().unwrap()),
        })
    }

    /// Write the low `1 << size` bytes of `v`.
    #[inline(always)]
    pub fn write(&mut self, addr: u64, size: u8, v: u64) -> Result<(), u64> {
        let n = 1usize << size;
        let i = self.index(addr, n)?;
        self.data[i..i + n].copy_from_slice(&v.to_le_bytes()[..n]);
        self.touch(i, n);
        Ok(())
    }

    #[inline(always)]
    pub fn read_u32(&self, addr: u64) -> Result<u32, u64> {
        self.read(addr, 2).map(|v| v as u32)
    }
}
