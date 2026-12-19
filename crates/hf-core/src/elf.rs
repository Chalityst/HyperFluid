//! ELF64 loader for AArch64 executables (static `ET_EXEC` and static-PIE `ET_DYN`).

use crate::machine::Machine;
use crate::memory::{PROT_R, PROT_W, PROT_X};

const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const PT_PHDR: u32 = 6;
const EM_AARCH64: u16 = 183;
const EM_X86_64: u16 = 62;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;

/// Load address used for position-independent (`ET_DYN`) images.
pub const PIE_BIAS: u64 = 0x40_0000;

#[derive(Debug, Clone)]
pub struct LoadedElf {
    pub entry: u64,
    /// Guest address of the program headers (for `AT_PHDR`).
    pub phdr: u64,
    pub phnum: u64,
    pub phent: u64,
    /// Lowest and highest guest address covered by `PT_LOAD` segments.
    pub start: u64,
    pub end: u64,
    pub bias: u64,
    /// Requested dynamic linker (`PT_INTERP`), e.g. `/system/bin/linker64`.
    pub interp: Option<String>,
}

fn u16_at(d: &[u8], o: usize) -> Result<u16, String> {
    d.get(o..o + 2).map(|b| u16::from_le_bytes(b.try_into().unwrap())).ok_or_else(|| "truncated ELF".into())
}
fn u32_at(d: &[u8], o: usize) -> Result<u32, String> {
    d.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).ok_or_else(|| "truncated ELF".into())
}
fn u64_at(d: &[u8], o: usize) -> Result<u64, String> {
    d.get(o..o + 8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).ok_or_else(|| "truncated ELF".into())
}

pub fn is_elf(data: &[u8]) -> bool {
    data.starts_with(b"\x7fELF")
}

struct Seg {
    p_type: u32,
    /// PF_X = 1, PF_W = 2, PF_R = 4.
    flags: u32,
    off: u64,
    vaddr: u64,
    filesz: u64,
    memsz: u64,
}

struct Parsed {
    dynamic: bool,
    entry: u64,
    phoff: u64,
    phent: u64,
    segs: Vec<Seg>,
    arch: crate::machine::Arch,
}

fn parse(data: &[u8]) -> Result<Parsed, String> {
    if !is_elf(data) {
        return Err("not an ELF file".into());
    }
    if data.get(4) != Some(&2) || data.get(5) != Some(&1) {
        return Err("not a 64-bit little-endian ELF".into());
    }
    let arch = match u16_at(data, 18)? {
        EM_AARCH64 => crate::machine::Arch::Arm64,
        EM_X86_64 => crate::machine::Arch::X64,
        _ => return Err("not an AArch64 or x86-64 ELF".into()),
    };
    let dynamic = match u16_at(data, 16)? {
        ET_EXEC => false,
        ET_DYN => true,
        t => return Err(format!("unsupported ELF type {t}")),
    };
    let phoff = u64_at(data, 32)?;
    let phent = u16_at(data, 54)? as u64;
    let phnum = u16_at(data, 56)? as u64;
    if phent < 56 {
        return Err("bad program header size".into());
    }
    let segs = (0..phnum)
        .map(|k| {
            let h = (phoff + k * phent) as usize;
            Ok(Seg {
                p_type: u32_at(data, h)?,
                flags: u32_at(data, h + 4)?,
                off: u64_at(data, h + 8)?,
                vaddr: u64_at(data, h + 16)?,
                filesz: u64_at(data, h + 32)?,
                memsz: u64_at(data, h + 40)?,
            })
        })
        .collect::<Result<_, String>>()?;
    Ok(Parsed { dynamic, entry: u64_at(data, 24)?, phoff, phent, segs, arch })
}

/// Lowest and highest (exclusive) virtual address of the `PT_LOAD` segments,
/// before relocation. Used to reserve space for a position-independent image.
pub fn span(data: &[u8]) -> Result<(u64, u64), String> {
    let p = parse(data)?;
    let loads = p.segs.iter().filter(|s| s.p_type == PT_LOAD);
    let lo = loads.clone().map(|s| s.vaddr).min().ok_or("no loadable segments")?;
    let hi = loads.map(|s| s.vaddr + s.memsz).max().unwrap_or(lo);
    Ok((lo, hi))
}

/// Load an executable; position-independent images go at [`PIE_BIAS`].
pub fn load(m: &mut Machine, data: &[u8]) -> Result<LoadedElf, String> {
    load_at(m, data, PIE_BIAS)
}

/// Map the `PT_LOAD` segments of `data` into `m`'s address space, with
/// their permissions, and copy them in. `ET_DYN` images are shifted by
/// `dyn_bias`; `ET_EXEC` images load at their own addresses.
pub fn load_at(m: &mut Machine, data: &[u8], dyn_bias: u64) -> Result<LoadedElf, String> {
    let p = parse(data)?;
    m.cpu.arch = p.arch;
    let bias = if p.dynamic { dyn_bias } else { 0 };
    // Pages and their permissions (segments may share a page: union them).
    let mut pages: std::collections::BTreeMap<u64, u8> = Default::default();
    for s in p.segs.iter().filter(|s| s.p_type == PT_LOAD && s.memsz > 0) {
        let prot = (if s.flags & 4 != 0 { PROT_R } else { 0 }) | (if s.flags & 2 != 0 { PROT_W } else { 0 }) | (if s.flags & 1 != 0 { PROT_X } else { 0 });
        let (lo, hi) = ((s.vaddr + bias) >> 12, (s.vaddr + bias + s.memsz).div_ceil(4096));
        if hi - lo > 1 << 20 {
            return Err("segment larger than 4 GiB".into());
        }
        for pg in lo..hi {
            *pages.entry(pg).or_default() |= prot;
        }
    }
    let mut it = pages.into_iter().peekable();
    while let Some((first, prot)) = it.next() {
        let mut last = first;
        while let Some(&(n, pr)) = it.peek() {
            if n != last + 1 || pr != prot {
                break;
            }
            last = n;
            it.next();
        }
        m.mem.map_anon(first << 12, (last - first + 1) << 12, prot);
    }
    let mut phdr = None;
    let mut interp = None;
    let mut start = u64::MAX;
    let mut end = 0;
    for s in &p.segs {
        match s.p_type {
            PT_INTERP => {
                interp = data
                    .get(s.off as usize..(s.off + s.filesz) as usize)
                    .map(|b| String::from_utf8_lossy(b).trim_end_matches('\0').to_string());
            }
            PT_PHDR => phdr = Some(s.vaddr + bias),
            PT_LOAD => {
                if s.filesz > s.memsz {
                    return Err("segment file size exceeds memory size".into());
                }
                let src = data
                    .get(s.off as usize..(s.off + s.filesz) as usize)
                    .ok_or("segment extends past end of file")?;
                let addr = s.vaddr + bias;
                m.load(addr, src).map_err(|a| format!("segment could not be loaded (at {a:#x})"))?;
                if phdr.is_none() && (s.off..s.off + s.filesz).contains(&p.phoff) {
                    phdr = Some(addr + (p.phoff - s.off));
                }
                start = start.min(addr);
                end = end.max(addr + s.memsz);
            }
            _ => {}
        }
    }
    if end == 0 {
        return Err("no loadable segments".into());
    }
    Ok(LoadedElf {
        entry: p.entry + bias,
        phdr: phdr.unwrap_or(0),
        phnum: p.segs.len() as u64,
        phent: p.phent,
        start,
        end,
        bias,
        interp,
    })
}
