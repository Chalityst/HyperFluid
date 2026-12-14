//! ELF64 loader for AArch64 executables (static `ET_EXEC` and static-PIE `ET_DYN`).

use crate::machine::Machine;

const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const PT_PHDR: u32 = 6;
const EM_AARCH64: u16 = 183;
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

/// Copy the `PT_LOAD` segments of `data` into `m`'s memory.
pub fn load(m: &mut Machine, data: &[u8]) -> Result<LoadedElf, String> {
    if !is_elf(data) {
        return Err("not an ELF file".into());
    }
    if data.get(4) != Some(&2) || data.get(5) != Some(&1) {
        return Err("not a 64-bit little-endian ELF".into());
    }
    if u16_at(data, 18)? != EM_AARCH64 {
        return Err("not an AArch64 ELF".into());
    }
    let bias = match u16_at(data, 16)? {
        ET_EXEC => 0,
        ET_DYN => PIE_BIAS,
        t => return Err(format!("unsupported ELF type {t}")),
    };
    let entry = u64_at(data, 24)?;
    let phoff = u64_at(data, 32)? as usize;
    let phent = u16_at(data, 54)? as usize;
    let phnum = u16_at(data, 56)? as usize;
    if phent < 56 {
        return Err("bad program header size".into());
    }

    let mut phdr = None;
    let mut start = u64::MAX;
    let mut end = 0;
    for k in 0..phnum {
        let h = phoff + k * phent;
        let p_type = u32_at(data, h)?;
        let off = u64_at(data, h + 8)?;
        let vaddr = u64_at(data, h + 16)?;
        let filesz = u64_at(data, h + 32)?;
        let memsz = u64_at(data, h + 40)?;
        match p_type {
            PT_INTERP => {
                let path = data
                    .get(off as usize..(off + filesz) as usize)
                    .map(|s| String::from_utf8_lossy(s).trim_end_matches('\0').to_string())
                    .unwrap_or_default();
                return Err(format!(
                    "dynamically linked (needs {path}); only static executables are supported so far"
                ));
            }
            PT_PHDR => phdr = Some(vaddr + bias),
            PT_LOAD => {
                if filesz > memsz {
                    return Err("segment file size exceeds memory size".into());
                }
                let src = data
                    .get(off as usize..(off + filesz) as usize)
                    .ok_or("segment extends past end of file")?;
                let addr = vaddr + bias;
                let oob = |a: u64| format!("segment does not fit in guest RAM (at {a:#x})");
                m.load(addr, src).map_err(oob)?;
                if memsz > filesz {
                    m.load(addr + filesz, &vec![0; (memsz - filesz) as usize]).map_err(oob)?;
                }
                if phdr.is_none() && (off..off + filesz).contains(&(phoff as u64)) {
                    phdr = Some(addr + (phoff as u64 - off));
                }
                start = start.min(addr);
                end = end.max(addr + memsz);
            }
            _ => {}
        }
    }
    if end == 0 {
        return Err("no loadable segments".into());
    }
    Ok(LoadedElf {
        entry: entry + bias,
        phdr: phdr.unwrap_or(0),
        phnum: phnum as u64,
        phent: phent as u64,
        start,
        end,
        bias,
    })
}
