//! How Android's driver writes Vulkan calls and reads their answers: the
//! same walk over [`super::table`]'s descriptions, once for each way.
//!
//! All of it comes from apps: every length is checked against what is left,
//! and a call that does not fit its description is refused as a whole.

use super::table::STRUCTS;

/// One element that a pointer points to.
#[derive(Clone, Copy, Debug)]
pub enum E {
    Bytes(u32),
    /// `size_t`: big-endian on the wire, as all lengths there.
    Size,
    Handle(u8),
    Struct(u16),
}

/// How many of them; places are offsets in the same structure.
#[derive(Clone, Copy, Debug)]
pub enum Len {
    One,
    /// As this field says, of so many bytes.
    At(u16, u8),
    /// A quarter of this `size_t` (shaders, in words).
    Quarter(u16),
    /// A bit for each sample.
    Mask(u16),
    /// What this pointer points to.
    Deref(u16, u8),
    /// A field of the structure that this pointer points to.
    Via(u16, u16),
}

#[derive(Clone, Copy, Debug)]
pub enum What {
    Bytes(u32),
    Size,
    Handle(u8),
    Struct(u16, u32),
    /// `pNext`
    Next,
    Str,
    Strs(u16),
    /// Whether it is there is only told if the last says so.
    Ptr(E, Len, bool),
    /// A pointer that has no meaning on another computer.
    Never,
}

pub struct F {
    pub at: u16,
    pub k: What,
}

pub struct S {
    pub name: &'static str,
    pub size: u32,
    /// Its `sType`.
    pub tag: u32,
    pub fields: &'static [F],
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Ret {
    Void,
    Result,
    Word,
    Long,
}

pub struct C {
    pub op: u32,
    pub name: &'static str,
    pub ret: Ret,
    /// Bits: arguments that are answers, and that are `float`.
    pub out: u32,
    pub floats: u32,
    /// Each 8 bytes further.
    pub args: &'static [F],
}

/// `VkImportColorBufferGOOGLE`, which the registry does not have.
pub const IMPORT_COLOR: u32 = 1_000_385_000;
static IMPORT_COLOR_S: S = S { name: "VkImportColorBufferGOOGLE", size: 24, tag: IMPORT_COLOR, fields: &[F { at: 0, k: What::Bytes(4) }, F { at: 8, k: What::Next }, F { at: 16, k: What::Bytes(4) }] };

pub fn tagged(tag: u32) -> Option<&'static S> {
    if tag == IMPORT_COLOR {
        return Some(&IMPORT_COLOR_S);
    }
    STRUCTS.iter().find(|s| s.tag == tag && tag != 0)
}

/// Memory for one call's structures, given back with it.
#[derive(Default)]
pub struct Arena {
    blocks: Vec<Vec<u64>>,
    used: usize,
}

const MOST: usize = 256 << 20;

impl Arena {
    /// `n` zeros, aligned to 8 bytes.
    pub fn take(&mut self, n: usize) -> Result<*mut u8, String> {
        self.used += n;
        if self.used > MOST {
            return Err("a call of too many bytes".into());
        }
        self.blocks.push(vec![0; n.div_ceil(8).max(1)]);
        Ok(self.blocks.last_mut().unwrap().as_mut_ptr() as *mut u8)
    }

    pub fn put<T: Copy>(&mut self, v: T) -> Result<*mut T, String> {
        let p = self.take(std::mem::size_of::<T>())? as *mut T;
        // SAFETY: just taken, large enough and aligned (nothing here needs more than 8).
        unsafe { p.write(v) };
        Ok(p)
    }
}

pub struct Reader<'a> {
    pub b: &'a [u8],
    pub at: usize,
}

impl<'a> Reader<'a> {
    pub fn left(&self) -> usize {
        self.b.len() - self.at
    }

    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8], String> {
        if n > self.left() {
            return Err(format!("{n} bytes wanted, {} left", self.left()));
        }
        self.at += n;
        Ok(&self.b[self.at - n..self.at])
    }

    pub fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }

    pub fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap()))
    }

    fn be32(&mut self) -> Result<u32, String> {
        self.u32().map(u32::swap_bytes)
    }

    fn be64(&mut self) -> Result<u64, String> {
        self.u64().map(u64::swap_bytes)
    }
}

/// A field that says how many.
///
/// # Safety
/// `base` must be a structure that has it.
unsafe fn number(base: *const u8, at: usize, size: u8) -> usize {
    let p = unsafe { base.add(at) };
    match size {
        1 => (unsafe { p.read() }) as usize,
        2 => (unsafe { (p as *const u16).read_unaligned() }) as usize,
        4 => (unsafe { (p as *const u32).read_unaligned() }) as usize,
        _ => (unsafe { (p as *const u64).read_unaligned() }) as usize,
    }
}

/// # Safety
/// `base` must be the structure that `l` is of, its earlier fields filled in.
unsafe fn count(base: *const u8, l: Len) -> usize {
    let pointer = |at: u16| (unsafe { number(base, at as usize, 8) }) as *const u8;
    match l {
        Len::One => 1,
        Len::At(at, size) => unsafe { number(base, at as usize, size) },
        Len::Quarter(at) => (unsafe { number(base, at as usize, 8) }) / 4,
        Len::Mask(at) => (unsafe { number(base, at as usize, 4) }).div_ceil(32),
        Len::Deref(at, size) => match pointer(at) {
            p if p.is_null() => 0,
            p => unsafe { number(p, 0, size) },
        },
        Len::Via(at, inner) => match pointer(at) {
            p if p.is_null() => 0,
            p => unsafe { number(p, inner as usize, 4) },
        },
    }
}

fn width(e: E) -> usize {
    match e {
        E::Bytes(n) => n as usize,
        E::Size | E::Handle(_) => 8,
        E::Struct(i) => STRUCTS[i as usize].size as usize,
    }
}

/// What a handle of the app is here, by its kind.
pub type Unbox<'a> = &'a dyn Fn(u8, u64) -> Result<u64, String>;

/// Fill in the fields at `base` from `r`. Handles that are only places for
/// answers (bits of `out`) stay empty.
///
/// # Safety
/// `base` must have room for all `fields`.
pub unsafe fn unpack(fields: &[F], base: *mut u8, out: u32, r: &mut Reader, a: &mut Arena, unbox: Unbox) -> Result<(), String> {
    for (i, f) in fields.iter().enumerate() {
        let to = unsafe { base.add(f.at as usize) };
        let point = |p: *mut u8| unsafe { (to as *mut *mut u8).write_unaligned(p) };
        match f.k {
            What::Bytes(n) => {
                let b = r.bytes(n as usize)?;
                unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), to, b.len()) };
            }
            What::Size => unsafe { (to as *mut u64).write_unaligned(r.be64()?) },
            What::Handle(k) => {
                let h = unbox(k, r.u64()?)?;
                unsafe { (to as *mut u64).write_unaligned(h) };
            }
            What::Struct(s, n) => {
                let s = &STRUCTS[s as usize];
                for i in 0..n as usize {
                    unsafe { unpack(s.fields, to.add(i * s.size as usize), 0, r, a, unbox)? };
                }
            }
            What::Next => {
                if r.be32()? != 0 {
                    let tag = r.u32()?;
                    let s = tagged(tag).ok_or_else(|| format!("no structure {tag}"))?;
                    let p = a.take(s.size as usize)?;
                    unsafe { unpack(s.fields, p, 0, r, a, unbox)? };
                    point(p);
                }
            }
            What::Str => point(string(r, a)?),
            What::Strs(n) => {
                let count = r.be32()? as usize;
                if count > r.left() {
                    return Err("too many names".into());
                }
                let list = a.take(8 * count)? as *mut *mut u8;
                for i in 0..count {
                    let s = string(r, a)?;
                    unsafe { list.add(i).write(s) };
                }
                // (The count that Vulkan reads must be that of the list.)
                unsafe { (base.add(n as usize) as *mut u32).write_unaligned(count as u32) };
                point(list as *mut u8);
            }
            What::Never => {
                if r.be64()? != 0 {
                    return Err(format!("argument {i} is an address of the app"));
                }
            }
            What::Ptr(e, l, told) => {
                if told && r.be64()? == 0 {
                    continue;
                }
                let (n, w) = (unsafe { count(base, l) }, width(e));
                // (No element is shorter on the wire than a byte.)
                if n > r.left() {
                    return Err(format!("argument {i}: {n} elements, {} bytes left", r.left()));
                }
                let p = a.take(n * w)?;
                for i2 in 0..if let E::Bytes(_) = e { 0 } else { n } {
                    let to = unsafe { p.add(i2 * w) };
                    match e {
                        E::Handle(k) => {
                            let h = r.u64()?;
                            let h = if out >> i & 1 != 0 { 0 } else { unbox(k, h)? };
                            unsafe { (to as *mut u64).write(h) };
                        }
                        E::Struct(s) => unsafe { unpack(STRUCTS[s as usize].fields, to, 0, r, a, unbox)? },
                        _ => unsafe { (to as *mut u64).write(r.be64()?) },
                    }
                }
                if let E::Bytes(w) = e {
                    let b = r.bytes(n * w as usize)?;
                    unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), p, b.len()) };
                }
                point(p);
            }
        }
    }
    Ok(())
}

fn string(r: &mut Reader, a: &mut Arena) -> Result<*mut u8, String> {
    // (No name is empty: that is how the driver writes that there is none.)
    let n = r.be32()? as usize;
    if n == 0 {
        return Ok(std::ptr::null_mut());
    }
    let b = r.bytes(n)?;
    let p = a.take(n + 1)?;
    // SAFETY: one byte more than that was taken; it stays 0.
    unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), p, n) };
    Ok(p)
}

/// Write the fields at `base` as an answer; of arguments only those in
/// `out`. Handles must be the app's already.
///
/// # Safety
/// `base` must be as [`unpack`] and Vulkan filled it in.
pub unsafe fn pack(fields: &[F], base: *const u8, out: u32, to: &mut Vec<u8>) {
    for (_, f) in fields.iter().enumerate().filter(|(i, _)| out >> (*i).min(31) & 1 != 0) {
        let from = unsafe { base.add(f.at as usize) };
        let word = || unsafe { (from as *const u64).read_unaligned() };
        match f.k {
            What::Bytes(n) => to.extend_from_slice(unsafe { std::slice::from_raw_parts(from, n as usize) }),
            What::Size => to.extend(word().to_be_bytes()),
            What::Handle(_) => to.extend(word().to_le_bytes()),
            What::Struct(s, n) => {
                let s = &STRUCTS[s as usize];
                for i in 0..n as usize {
                    unsafe { pack(s.fields, from.add(i * s.size as usize), !0, to) };
                }
            }
            What::Next => {
                let p = word() as *const u32;
                match (!p.is_null()).then(|| tagged(unsafe { p.read() })).flatten() {
                    Some(s) => {
                        to.extend(s.size.to_be_bytes());
                        to.extend(s.tag.to_le_bytes());
                        unsafe { pack(s.fields, p as *const u8, !0, to) };
                    }
                    None => to.extend([0; 4]),
                }
            }
            // (No answer has any.)
            What::Str | What::Strs(_) => to.extend([0; 4]),
            What::Never => to.extend([0; 8]),
            What::Ptr(e, l, told) => {
                let p = word() as *const u8;
                if told {
                    to.extend((!p.is_null() as u64).to_be_bytes());
                }
                if p.is_null() {
                    continue;
                }
                let (n, w) = (unsafe { count(base, l) }, width(e));
                match e {
                    E::Bytes(_) | E::Handle(_) => to.extend_from_slice(unsafe { std::slice::from_raw_parts(p, n * w) }),
                    E::Size => (0..n).for_each(|i| to.extend(unsafe { (p as *const u64).add(i).read() }.to_be_bytes())),
                    E::Struct(s) => (0..n).for_each(|i| unsafe { pack(STRUCTS[s as usize].fields, p.add(i * w), !0, to) }),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vk::table::COMMANDS;

    fn command(name: &str) -> &'static C {
        COMMANDS.iter().find(|c| c.name == name).unwrap()
    }

    fn read(c: &C, b: &[u8], a: &mut Arena) -> Result<(Vec<u64>, usize), String> {
        let mut frame = vec![0u64; c.args.len()];
        let mut r = Reader { b, at: 0 };
        unsafe { unpack(c.args, frame.as_mut_ptr() as *mut u8, c.out, &mut r, a, &|_, h| Ok(h + 1))? };
        Ok((frame, r.at))
    }

    #[test]
    fn reads_an_instance() {
        let mut b = Vec::new();
        b.extend(1u32.to_le_bytes()); // sType
        b.extend([0; 8]); // no pNext, flags
        b.extend(1u64.to_be_bytes()); // an application
        b.extend([0; 8]);
        for name in ["app", ""] {
            b.extend((name.len() as u32).to_be_bytes());
            b.extend(name.bytes());
            b.extend(7u32.to_le_bytes());
        }
        b.extend((1u32 << 22).to_le_bytes());
        b.extend([0; 8]); // no layers
        b.extend(1u32.to_le_bytes());
        b.extend(1u32.to_be_bytes());
        b.extend(3u32.to_be_bytes());
        b.extend(b"ext");
        b.extend([0; 16]); // no allocator; room for the handle
        let mut a = Arena::default();
        let (f, n) = read(command("vkCreateInstance"), &b, &mut a).unwrap();
        assert_eq!(n, b.len());
        unsafe {
            let info = f[0] as *const u64;
            let app = info.add(3).read() as *const u64;
            assert_eq!(std::ffi::CStr::from_ptr(app.add(2).read() as *const _).to_bytes(), b"app");
            let names = info.add(7).read() as *const *const std::ffi::c_char;
            assert_eq!(std::ffi::CStr::from_ptr(names.read()).to_bytes(), b"ext");
            assert_eq!((f[2] as *const u64).read(), 0, "a place for an answer is no handle");
        }
        // Anything cut off is refused, and never read past.
        for n in 0..b.len() {
            assert!(read(command("vkCreateInstance"), &b[..n], &mut a).is_err(), "{n}");
        }
    }

    #[test]
    fn answers_lists() {
        // Two of them, and room for two handles.
        let c = command("vkEnumeratePhysicalDevices");
        let mut b = 5u64.to_le_bytes().to_vec();
        b.extend(9u64.to_be_bytes());
        b.extend(2u32.to_le_bytes());
        b.extend(9u64.to_be_bytes());
        b.extend([0; 16]);
        let mut a = Arena::default();
        let (f, n) = read(c, &b, &mut a).unwrap();
        assert_eq!((n, f[0]), (b.len(), 6));
        let mut to = Vec::new();
        unsafe {
            (f[2] as *mut u64).write(0x11);
            pack(c.args, f.as_ptr() as *const u8, c.out, &mut to);
        }
        assert_eq!(to.len(), 8 + 4 + 8 + 16);
        assert_eq!(to[20], 0x11);
    }

    #[test]
    fn refuses_huge_counts() {
        // 4 billion wait semaphores in no bytes.
        let c = command("vkQueueSubmitAsyncGOOGLE");
        let mut b = 1u64.to_le_bytes().to_vec();
        b.extend(u32::MAX.to_le_bytes());
        assert!(read(c, &b, &mut Arena::default()).is_err());
    }
}
