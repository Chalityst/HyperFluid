//! A read-only EROFS reader: newer Android images pack some APEX packages
//! with it (Google Play services is in one).
//!
//! Supports what those use: compact and extended inodes; files stored
//! plain, or with their end beside the inode; and files compressed with LZ4
//! whose index is in the compact form, with clusters of any size. Other
//! variants (chunks, fragments, LZMA, ...) are refused.

use crate::ext4::{bad, le16, le32, Fs, Inode, Source, S_IFDIR};
use std::io;

pub(crate) const MAGIC: u32 = 0xe0f5_e1e2;
/// Features known here: LZ4 with zero padding, and big clusters (with the
/// compression settings after the superblock, not needed to read).
const KNOWN: u32 = 0x1 | 0x2;

// How a file is stored.
const PLAIN: u16 = 0;
const INLINE: u16 = 2;
const COMPACT_INDEX: u16 = 3;

// Flags of a compressed file's index.
const TWO_BYTE: u16 = 0x1;
const BIG_CLUSTERS: u16 = 0x2 | 0x4;
const KNOWN_ADVISE: u16 = TWO_BYTE | BIG_CLUSTERS;

/// An index entry that starts no extent, and the flag in its value: the
/// rest is the number of blocks the extent is packed in.
const NONHEAD: u32 = 2;
const HEAD1: u32 = 1;
const BLOCK_COUNT: u32 = 1 << 11;

pub struct Erofs {
    src: Source,
    block: u64,
    meta: u64,
    root: u32,
}

/// Where an inode's data is.
struct Place {
    layout: u16,
    size: u64,
    first_block: u64,
    /// The image offset after the inode and its attributes.
    end: u64,
}

impl Erofs {
    pub(crate) fn open(mut src: Source) -> io::Result<Erofs> {
        let mut sb = [0u8; 128];
        src.read_at(1024, &mut sb)?;
        if le32(&sb, 0) != MAGIC {
            return Err(bad("not an EROFS filesystem"));
        }
        let (bits, features) = (sb[12], le32(&sb, 80));
        if bits != 12 || features & !KNOWN != 0 {
            return Err(bad(&format!("EROFS with features {features:#x} and {bits}-bit blocks")));
        }
        Ok(Erofs { src, block: 1 << bits, meta: (le32(&sb, 40) as u64) << bits, root: le16(&sb, 14) as u32 })
    }

    fn read(&mut self, at: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut v = vec![0; len];
        self.src.read_at(at, &mut v)?;
        Ok(v)
    }

    fn load(&mut self, nid: u32) -> io::Result<(Inode, Place)> {
        let at = self.meta + nid as u64 * 32;
        let b = self.read(at, 32)?;
        let format = le16(&b, 0);
        let extended = format & 1 != 0;
        let (size, uid, gid, len) = if extended {
            let x = self.read(at + 32, 32)?;
            (u64::from_le_bytes(b[8..16].try_into().unwrap()), le32(&b, 24), le32(&b, 28), 32 + x.len() as u64)
        } else {
            (le32(&b, 8) as u64, le16(&b, 24) as u32, le16(&b, 26) as u32, 32)
        };
        let attrs = match le16(&b, 2) as u64 {
            0 => 0,
            n => 12 + 4 * (n - 1),
        };
        let place = Place { layout: format >> 1 & 7, size, first_block: le32(&b, 16) as u64, end: at + len + attrs };
        Ok((Inode::new(nid, le16(&b, 4), uid, gid, size), place))
    }

    fn contents(&mut self, p: &Place) -> io::Result<Vec<u8>> {
        let start = p.first_block * self.block;
        match p.layout {
            PLAIN => self.read(start, p.size as usize),
            INLINE => {
                // The last block's worth is right after the inode.
                let whole = p.size.saturating_sub(1) / self.block * self.block;
                let mut v = if whole > 0 { self.read(start, whole as usize)? } else { Vec::new() };
                v.extend(self.read(p.end, (p.size - whole) as usize)?);
                Ok(v)
            }
            COMPACT_INDEX => self.unpack(p),
            n => Err(bad(&format!("EROFS file layout {n}"))),
        }
    }

    /// A compressed file. Its index has an entry for each block of the
    /// contents: whether an extent starts in it (and where), or how far
    /// back the one it belongs to does.
    fn unpack(&mut self, p: &Place) -> io::Result<Vec<u8>> {
        if p.size == 0 {
            return Ok(Vec::new());
        }
        let map = p.end.next_multiple_of(8);
        let h = self.read(map, 8)?;
        let (advise, algorithm, cluster) = (le16(&h, 4), h[6], h[7]);
        if advise & !KNOWN_ADVISE != 0 || algorithm != 0 || cluster != 0 {
            return Err(bad(&format!("EROFS compression {algorithm} (flags {advise:#x}, {cluster:#x})")));
        }
        let big = advise & BIG_CLUSTERS != 0;
        let count = p.size.div_ceil(self.block);
        let entries = self.index(map + 8, count, advise & TWO_BYTE != 0)?;

        // The extents: (start in the file, compressed?, blocks). Their
        // packed blocks lie one after another.
        let mut extents: Vec<(u64, bool, u64)> = Vec::new();
        let mut at = 0;
        for (i, e) in entries.iter().enumerate() {
            if e.kind == NONHEAD {
                continue;
            }
            if e.kind > HEAD1 {
                return Err(bad("EROFS with a second algorithm"));
            }
            let blocks = match entries.get(i + 1) {
                Some(n) if big && n.kind == NONHEAD && n.value & BLOCK_COUNT != 0 => (n.value & !BLOCK_COUNT) as u64,
                _ => 1,
            };
            if let Some(b) = e.block {
                // The number of the pack's first extent, less one if there
                // are no big clusters. (Extents could be elsewhere.)
                let b = b as u64 + !big as u64;
                if extents.is_empty() {
                    at = b;
                } else if at + extents.iter().map(|x| x.2).sum::<u64>() != b {
                    return Err(bad("EROFS file in pieces"));
                }
            }
            extents.push((i as u64 * self.block + e.value as u64, e.kind == HEAD1, blocks));
        }
        if at == 0 || extents[0].0 != 0 {
            return Err(bad("bad EROFS index"));
        }
        let mut out = Vec::with_capacity(p.size as usize);
        at *= self.block;
        for (i, &(start, packed, blocks)) in extents.iter().enumerate() {
            let end = extents.get(i + 1).map_or(p.size, |n| n.0);
            let len = end.checked_sub(start).ok_or_else(|| bad("bad EROFS index"))? as usize;
            let data = self.read(at, (blocks * self.block) as usize)?;
            if packed {
                // Zeros come first, so that the data ends with the block.
                let skip = data.iter().position(|&b| b != 0).unwrap_or(data.len());
                lz4(&data[skip..], &mut out, len)?;
            } else {
                out.extend(data.get(..len).ok_or_else(|| bad("bad EROFS index"))?);
            }
            at += blocks * self.block;
        }
        Ok(out)
    }

    /// The index at `at`: packs of 2 entries in 8 bytes up to a 32-byte
    /// boundary, then (`two_byte`) of 16 in 32 bytes, and of 2 again for
    /// the rest. A pack is its 14-bit entries, then a block number.
    fn index(&mut self, at: u64, count: u64, two_byte: bool) -> io::Result<Vec<Entry>> {
        let lead = ((32 - at % 32) / 4 % 8).min(count.next_multiple_of(2));
        let dense = if two_byte { count.saturating_sub(lead) / 16 * 16 } else { 0 };
        let rest = count.saturating_sub(lead + dense);
        let bytes = self.read(at, (lead * 4 + dense * 2 + rest.next_multiple_of(2) * 4) as usize)?;
        let mut v = Vec::with_capacity(count as usize);
        let mut p = 0;
        while (v.len() as u64) < count {
            let done = v.len() as u64;
            let n = if done >= lead && done < lead + dense { 16 } else { 2 };
            let size = if n == 16 { 32 } else { 8 };
            let pack = bytes.get(p..p + size).ok_or_else(|| bad("bad EROFS index"))?;
            let block = le32(pack, size - 4);
            // (Entries are `step` bits apart, 14 of them used.)
            let step = (size - 4) * 8 / n;
            for i in 0..n {
                let bit = i * step;
                let mut w = [0u8; 4];
                let from = &pack[bit / 8..(bit / 8 + 4).min(size)];
                w[..from.len()].copy_from_slice(from);
                let e = u32::from_le_bytes(w) >> (bit % 8);
                v.push(Entry { value: e & 0xfff, kind: e >> 12 & 3, block: (i == 0).then_some(block) });
            }
            p += size;
        }
        v.truncate(count as usize);
        Ok(v)
    }
}

struct Entry {
    value: u32,
    kind: u32,
    /// The pack's block number, for the first in a pack.
    block: Option<u32>,
}

/// Decompress an LZ4 block: `len` more bytes onto `out`.
fn lz4(data: &[u8], out: &mut Vec<u8>, len: usize) -> io::Result<()> {
    let end = out.len() + len;
    lz4_all(data, out, len)?;
    if out.len() == end { Ok(()) } else { Err(bad("bad LZ4 data")) }
}

/// The same for a block that doesn't say how much is in it: at most `len`.
pub(crate) fn lz4_all(data: &[u8], out: &mut Vec<u8>, len: usize) -> io::Result<()> {
    let (base, end) = (out.len(), out.len() + len);
    let mut at = 0;
    while out.len() < end {
        let token = byte(data, &mut at)? as usize;
        let literals = length(token >> 4, data, &mut at)?;
        let from = data.get(at..at + literals).ok_or_else(|| bad("bad LZ4 data"))?;
        out.extend(&from[..literals.min(end - out.len())]);
        at += literals;
        if out.len() >= end || at == data.len() {
            break;
        }
        let back = byte(data, &mut at)? as usize | (byte(data, &mut at)? as usize) << 8;
        let n = (length(token & 15, data, &mut at)? + 4).min(end - out.len());
        if back == 0 || back > out.len() - base {
            return Err(bad("bad LZ4 data"));
        }
        // (The copy may run into what it writes.)
        for _ in 0..n {
            out.push(out[out.len() - back]);
        }
    }
    Ok(())
}

fn byte(data: &[u8], at: &mut usize) -> io::Result<u8> {
    *at += 1;
    data.get(*at - 1).copied().ok_or_else(|| bad("bad LZ4 data"))
}

/// A length whose first four bits are `n`: 15 goes on in further bytes.
fn length(mut n: usize, data: &[u8], at: &mut usize) -> io::Result<usize> {
    if n == 15 {
        loop {
            let b = byte(data, at)?;
            n += b as usize;
            if b != 255 {
                break;
            }
        }
    }
    Ok(n)
}

impl Fs for Erofs {
    fn root(&self) -> u32 {
        self.root
    }

    fn inode(&mut self, ino: u32) -> io::Result<Inode> {
        self.load(ino).map(|l| l.0)
    }

    fn read_file(&mut self, ino: &Inode) -> io::Result<Vec<u8>> {
        let place = self.load(ino.ino)?.1;
        self.contents(&place)
    }

    /// Each block of a directory: entries (inode, where the name starts,
    /// type), then the names.
    fn read_dir(&mut self, dir: &Inode) -> io::Result<Vec<(String, u32)>> {
        if dir.kind() != S_IFDIR {
            return Err(bad("not a directory"));
        }
        let data = self.read_file(dir)?;
        let mut v = Vec::new();
        for b in data.chunks(self.block as usize) {
            let n = if b.len() < 12 { 0 } else { le16(b, 8) as usize / 12 };
            for i in 0..n {
                let name_at = |i: usize| b.get(i * 12..i * 12 + 12).map(|e| le16(e, 8) as usize);
                let from = name_at(i).ok_or_else(|| bad("bad EROFS directory"))?;
                let to = if i + 1 < n { name_at(i + 1).unwrap() } else { b.len() };
                let name = b.get(from..to).ok_or_else(|| bad("bad EROFS directory"))?;
                let name = name.split(|&c| c == 0).next().unwrap();
                if name != b"." && name != b".." {
                    v.push((String::from_utf8_lossy(name).into_owned(), le32(b, i * 12)));
                }
            }
        }
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lz4_blocks() {
        // "abc", then 9 bytes from 3 back, then "xyz" (and a cut-off end).
        let data = [0x35, b'a', b'b', b'c', 3, 0, 0x30, b'x', b'y', b'z'];
        let mut out = b"before".to_vec();
        lz4(&data, &mut out, 15).unwrap();
        assert_eq!(out, b"beforeabcabcabcabcxyz");
        let mut out = Vec::new();
        lz4(&data, &mut out, 5).unwrap();
        assert_eq!(out, b"abcab");
        assert!(lz4(&data, &mut Vec::new(), 16).is_err());
        assert!(lz4(&[0x10, b'a', 2, 0], &mut Vec::new(), 9).is_err());
        // A long run: 15 + 255 + 3 literals.
        let mut long = vec![0xf0, 255, 3];
        long.extend([7; 273]);
        let mut out = Vec::new();
        lz4(&long, &mut out, 273).unwrap();
        assert_eq!(out, [7; 273]);
    }
}
