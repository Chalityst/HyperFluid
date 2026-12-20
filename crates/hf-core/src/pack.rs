//! The system pack: files of the read-only partitions, in one host file.
//!
//! An Android boot opens over two thousand different system files, and on
//! Windows the first open of each can take 10 ms or more (a virus scanner
//! looks at every file as it is opened). So the first time a file is used,
//! its contents are appended to `<root>/.hfpack`, and from then on they
//! come from there: one file, opened once and mapped into memory. Pages are
//! copied out of the mapping only when the guest touches them.
//!
//! The pack is a sequence of records: header (magic, path length, size,
//! modification time), path, contents, end mark, padding to 8 bytes. A
//! record cut short by a crash is dropped. A file whose size or time no
//! longer matches its record is read again (the later record counts).
//! `HF_PACK=0` turns the pack off.

use crate::memory::{Shm, ShmRef};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::rc::Rc;

/// The pack's name in the root directory (hidden from the guest).
pub const NAME: &str = ".hfpack";

const MAGIC: u32 = 0x3150_4648; // "HFP1"
const END: u32 = 0x3145_4648; // "HFE1"
const HEADER: usize = 24;

/// Immutable bytes: part of a mapped file, or memory.
#[derive(Clone)]
pub struct Source(Bytes);

#[derive(Clone)]
enum Bytes {
    Mapped(Rc<View>, usize, usize),
    Memory(Rc<Vec<u8>>),
}

impl Source {
    pub fn bytes(&self) -> &[u8] {
        match &self.0 {
            Bytes::Mapped(v, at, len) => &v.bytes()[*at..*at + *len],
            Bytes::Memory(b) => b,
        }
    }
}

struct Record {
    at: u64,
    len: u64,
    mtime: u64,
}

pub struct Pack {
    /// Open for appending (None: another HyperFluid has it, or it can't be
    /// written).
    file: Option<File>,
    end: u64,
    /// The records there were at the start, in `base`.
    index: HashMap<String, Record>,
    base: Option<Rc<View>>,
    /// Files used so far.
    open: HashMap<String, ShmRef>,
}

impl Pack {
    pub fn load(root: &Path) -> Option<Pack> {
        if !cfg!(windows) || std::env::var("HF_PACK").as_deref() == Ok("0") {
            return None;
        }
        let path = root.join(NAME);
        let mut p = Pack { file: None, end: 0, index: HashMap::new(), base: None, open: HashMap::new() };
        let file = match exclusive(&path) {
            Ok(f) => f,
            Err(_) => {
                // (Read what another one has written so far.)
                if let Some(v) = shared(&path).and_then(|f| View::new(&f, 0, f.metadata().ok()?.len())) {
                    p.index = records(v.bytes()).0;
                    p.base = Some(Rc::new(v));
                }
                return Some(p);
            }
        };
        let len = file.metadata().ok()?.len();
        if len > 0 {
            let v = View::new(&file, 0, len)?;
            let (index, end) = records(v.bytes());
            if end < len {
                // Drop the incomplete record (not while the file is mapped).
                drop(v);
                file.set_len(end).ok()?;
                p.base = if end > 0 { Some(Rc::new(View::new(&file, 0, end)?)) } else { None };
            } else {
                p.base = Some(Rc::new(v));
            }
            (p.index, p.end) = (index, end);
        }
        p.file = Some(file);
        Some(p)
    }

    /// The contents of guest file `gpath` (at `host`, with this size and
    /// time).
    pub fn file(&mut self, gpath: &str, host: &Path, size: u64, mtime: u64) -> std::io::Result<ShmRef> {
        if let Some(o) = self.open.get(gpath) {
            return Ok(o.clone());
        }
        let packed = self.index.get(gpath).filter(|r| (r.len, r.mtime) == (size, mtime));
        let src = match (packed, &self.base) {
            (Some(r), Some(b)) => Source(Bytes::Mapped(b.clone(), r.at as usize, r.len as usize)),
            _ => {
                let data = std::fs::read(host)?;
                match self.append(gpath, &data, mtime) {
                    Some(s) => s,
                    None => Source(Bytes::Memory(Rc::new(data))),
                }
            }
        };
        let o = Shm::from_source(src, gpath);
        self.open.insert(gpath.to_string(), o.clone());
        Ok(o)
    }

    /// Add a record; its contents, mapped.
    fn append(&mut self, gpath: &str, data: &[u8], mtime: u64) -> Option<Source> {
        let f = self.file.as_mut()?;
        let mut head = Vec::with_capacity(HEADER + gpath.len());
        head.extend(MAGIC.to_le_bytes());
        head.extend((gpath.len() as u32).to_le_bytes());
        head.extend((data.len() as u64).to_le_bytes());
        head.extend(mtime.to_le_bytes());
        head.extend(gpath.as_bytes());
        let at = self.end + head.len() as u64;
        let mut tail = END.to_le_bytes().to_vec();
        tail.resize(tail.len() + pad(at + data.len() as u64 + 4), 0);
        let done = (|| {
            f.seek(SeekFrom::Start(self.end))?;
            f.write_all(&head)?;
            f.write_all(data)?;
            f.write_all(&tail)
        })();
        if done.is_err() {
            self.file = None; // (disk full: the cut record is dropped next time)
            return None;
        }
        self.end = at + (data.len() + tail.len()) as u64;
        if data.is_empty() {
            return None;
        }
        // A view starts at a multiple of 64 KiB.
        let from = at & !0xffff;
        let v = View::new(f, from, at + data.len() as u64 - from)?;
        Some(Source(Bytes::Mapped(Rc::new(v), (at - from) as usize, data.len())))
    }
}

fn pad(at: u64) -> usize {
    (at.next_multiple_of(8) - at) as usize
}

/// The complete records in `b`, and where they end.
fn records(b: &[u8]) -> (HashMap<String, Record>, u64) {
    let mut index = HashMap::new();
    let mut p = 0usize;
    let u32_at = |p: usize| b.get(p..p + 4).map(|x| u32::from_le_bytes(x.try_into().unwrap()));
    let u64_at = |p: usize| u64::from_le_bytes(b[p..p + 8].try_into().unwrap());
    while b.len() - p >= HEADER && u32_at(p) == Some(MAGIC) {
        let (n, len, mtime) = (u32_at(p + 4).unwrap() as usize, u64_at(p + 8), u64_at(p + 16));
        let at = p + HEADER + n;
        let Some(end) = usize::try_from(len).ok().and_then(|l| at.checked_add(l)).filter(|&e| e < b.len()) else { break };
        let next = (end as u64 + 4).next_multiple_of(8) as usize;
        let Ok(path) = std::str::from_utf8(&b[p + HEADER..at]) else { break };
        if u32_at(end) != Some(END) || next > b.len() {
            break;
        }
        index.insert(path.to_string(), Record { at: at as u64, len, mtime });
        p = next;
    }
    (index, p as u64)
}

#[cfg(windows)]
fn exclusive(path: &Path) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    OpenOptions::new().read(true).write(true).create(true).truncate(false).share_mode(1).open(path) // others may read
}

#[cfg(windows)]
fn shared(path: &Path) -> Option<File> {
    use std::os::windows::fs::OpenOptionsExt;
    OpenOptions::new().read(true).share_mode(3).open(path).ok()
}

#[cfg(not(windows))]
fn exclusive(_: &Path) -> std::io::Result<File> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(not(windows))]
fn shared(_: &Path) -> Option<File> {
    None
}

/// A read-only mapping of part of a host file.
struct View {
    ptr: *const u8,
    len: usize,
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn CreateFileMappingW(file: *mut c_void, sec: *const c_void, prot: u32, hi: u32, lo: u32, name: *const u16) -> *mut c_void;
        pub fn MapViewOfFile(map: *mut c_void, access: u32, hi: u32, lo: u32, len: usize) -> *mut c_void;
        pub fn UnmapViewOfFile(p: *const c_void) -> i32;
        pub fn CloseHandle(h: *mut c_void) -> i32;
    }
}

impl View {
    /// `len` bytes from `from` (a multiple of 64 KiB).
    #[cfg(windows)]
    fn new(f: &File, from: u64, len: u64) -> Option<View> {
        use std::os::windows::io::AsRawHandle;
        if len == 0 {
            return None;
        }
        // SAFETY: plain Win32 calls; the view keeps the mapping object alive.
        unsafe {
            let m = win::CreateFileMappingW(f.as_raw_handle() as _, std::ptr::null(), 2, 0, 0, std::ptr::null()); // PAGE_READONLY
            if m.is_null() {
                return None;
            }
            let p = win::MapViewOfFile(m, 4, (from >> 32) as u32, from as u32, len as usize); // FILE_MAP_READ
            win::CloseHandle(m);
            (!p.is_null()).then_some(View { ptr: p as *const u8, len: len as usize })
        }
    }

    #[cfg(not(windows))]
    fn new(_: &File, _: u64, _: u64) -> Option<View> {
        None
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: mapped until drop. Nobody changes these bytes: the pack
        // only grows, and is open without write sharing while in use.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            win::UnmapViewOfFile(self.ptr as _);
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    fn text(o: &ShmRef) -> Vec<u8> {
        let mut b = vec![0; o.borrow().len() + 10];
        let n = o.borrow().read_at(0, &mut b);
        b.truncate(n);
        b
    }

    #[test]
    fn keeps_files_across_runs() {
        let dir = std::env::temp_dir().join(format!("hfpack-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let big: Vec<u8> = (0..200_000u32).map(|i| (i * 7) as u8).collect();
        let host = dir.join("gone"); // (from the pack, the original isn't read)
        for (name, data) in [("a", &b"hello"[..]), ("b", &big), ("c", b"")] {
            std::fs::write(dir.join(name), data).unwrap();
        }
        {
            let mut p = Pack::load(&dir).unwrap();
            let mut q = Pack::load(&dir).unwrap(); // a second one reads only
            for p in [&mut p, &mut q] {
                assert_eq!(text(&p.file("/a", &dir.join("a"), 5, 1).unwrap()), b"hello");
                assert_eq!(text(&p.file("/b", &dir.join("b"), 200_000, 2).unwrap()), big);
                assert_eq!(text(&p.file("/c", &dir.join("c"), 0, 3).unwrap()), b"");
            }
            assert!(p.file("/d", &host, 1, 1).is_err());
        }
        {
            let mut p = Pack::load(&dir).unwrap();
            assert_eq!(text(&p.file("/b", &host, 200_000, 2).unwrap()), big);
            // Changed since: read again, and the new contents are kept.
            std::fs::write(dir.join("a"), b"hello!").unwrap();
            assert_eq!(text(&p.file("/a", &dir.join("a"), 6, 9).unwrap()), b"hello!");
        }
        // A record cut short is dropped, and the pack goes on from there.
        let f = OpenOptions::new().write(true).open(dir.join(NAME)).unwrap();
        let len = f.metadata().unwrap().len();
        f.set_len(len - 6).unwrap();
        drop(f);
        {
            let mut p = Pack::load(&dir).unwrap();
            assert_eq!(text(&p.file("/a", &host, 5, 1).unwrap()), b"hello", "the earlier record");
            assert!(p.file("/x", &dir.join("a"), 6, 9).is_ok());
        }
        let mut p = Pack::load(&dir).unwrap();
        assert_eq!(text(&p.file("/x", &host, 6, 9).unwrap()), b"hello!");
        drop(p);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
