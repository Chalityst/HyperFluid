//! A read-only ext4 reader, for Android system images (and the ext4
//! payloads inside APEX packages).
//!
//! Supports what Android's images use: extent-mapped files (plus classic
//! direct/indirect block maps), 32- and 64-bit group descriptors, inline
//! symlinks, linear and hashed (htree) directories read linearly, and
//! Android sparse images (expanded on the fly).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

const EXT4_MAGIC: u16 = 0xef53;
const SPARSE_MAGIC: u32 = 0xed26_ff3a;
const EXTENTS_FL: u32 = 0x8_0000;
const INLINE_DATA_FL: u32 = 0x1000_0000;
const INCOMPAT_64BIT: u32 = 0x80;

pub const S_IFMT: u16 = 0xf000;
pub const S_IFDIR: u16 = 0x4000;
pub const S_IFREG: u16 = 0x8000;
pub const S_IFLNK: u16 = 0xa000;

pub(crate) fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}
pub(crate) fn le16(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
pub(crate) fn le32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}

/// Random access to the image: a raw file (from `offset`), or an Android
/// sparse image mapped back to raw offsets.
pub(crate) enum Source {
    Raw(File, u64),
    /// Raw offset -> (length, where it is in the file, or None for zeros /
    /// a 4-byte fill pattern).
    Sparse(File, BTreeMap<u64, (u64, Chunk)>),
}

#[derive(Clone, Copy)]
pub(crate) enum Chunk {
    Data(u64),
    Fill(u32),
}

impl Source {
    fn open(mut f: File, offset: u64) -> io::Result<Source> {
        let mut h = [0u8; 28];
        f.seek(SeekFrom::Start(offset))?;
        f.read_exact(&mut h)?;
        if le32(&h, 0) != SPARSE_MAGIC {
            return Ok(Source::Raw(f, offset));
        }
        // sparse_header: magic, major, minor, file_hdr_sz, chunk_hdr_sz, blk_sz, total_blks, total_chunks
        let (fhdr, chdr, blk, chunks) = (le16(&h, 8) as u64, le16(&h, 10) as u64, le32(&h, 12) as u64, le32(&h, 20));
        let mut map = BTreeMap::new();
        let (mut pos, mut out) = (offset + fhdr, 0u64);
        for _ in 0..chunks {
            let mut c = [0u8; 12];
            f.seek(SeekFrom::Start(pos))?;
            f.read_exact(&mut c)?;
            let (ty, blocks, total) = (le16(&c, 0), le32(&c, 4) as u64, le32(&c, 8) as u64);
            let len = blocks * blk;
            match ty {
                0xcac1 => {
                    map.insert(out, (len, Chunk::Data(pos + chdr)));
                }
                0xcac2 => {
                    let mut v = [0u8; 4];
                    f.read_exact(&mut v)?;
                    map.insert(out, (len, Chunk::Fill(u32::from_le_bytes(v))));
                }
                0xcac3 => {} // don't care: zeros
                0xcac4 => {} // CRC
                _ => return Err(bad("bad sparse chunk")),
            }
            out += len;
            pos += total;
        }
        Ok(Source::Sparse(f, map))
    }

    pub(crate) fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        match self {
            Source::Raw(f, base) => {
                f.seek(SeekFrom::Start(*base + off))?;
                f.read_exact(buf)
            }
            Source::Sparse(f, map) => {
                let mut done = 0;
                while done < buf.len() {
                    let at = off + done as u64;
                    let piece = map.range(..=at).next_back().filter(|(&s, &(l, _))| at < s + l);
                    let (n, chunk) = match piece {
                        Some((&s, &(l, c))) => (((s + l - at) as usize).min(buf.len() - done), Some((c, at - s))),
                        None => {
                            // A hole: zeros up to the next chunk.
                            let next = map.range(at..).next().map_or(u64::MAX, |(&s, _)| s);
                            (((next - at) as usize).min(buf.len() - done), None)
                        }
                    };
                    let dst = &mut buf[done..done + n];
                    match chunk {
                        Some((Chunk::Data(p), rel)) => {
                            f.seek(SeekFrom::Start(p + rel))?;
                            f.read_exact(dst)?;
                        }
                        Some((Chunk::Fill(v), rel)) => {
                            for (i, d) in dst.iter_mut().enumerate() {
                                *d = v.to_le_bytes()[(rel as usize + i) % 4];
                            }
                        }
                        None => dst.fill(0),
                    }
                    done += n;
                }
                Ok(())
            }
        }
    }
}

/// An inode: what a directory entry names.
pub struct Inode {
    pub ino: u32,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    flags: u32,
    block: [u8; 60],
}

impl Inode {
    pub(crate) fn new(ino: u32, mode: u16, uid: u32, gid: u32, size: u64) -> Inode {
        Inode { ino, mode, uid, gid, size, flags: 0, block: [0; 60] }
    }

    pub fn kind(&self) -> u16 {
        self.mode & S_IFMT
    }
}

/// A read-only filesystem in an image.
pub trait Fs {
    /// The root directory's inode number.
    fn root(&self) -> u32;
    fn inode(&mut self, ino: u32) -> io::Result<Inode>;
    fn read_file(&mut self, ino: &Inode) -> io::Result<Vec<u8>>;
    /// (Name, inode number), without `.` and `..`.
    fn read_dir(&mut self, dir: &Inode) -> io::Result<Vec<(String, u32)>>;

    /// The inode at `path` (symlinks are not followed).
    fn lookup(&mut self, path: &str) -> io::Result<Inode> {
        let mut at = self.inode(self.root())?;
        for c in path.split('/').filter(|c| !c.is_empty()) {
            let e = self.read_dir(&at)?.into_iter().find(|(n, _)| n == c).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no {c:?} in {path:?}")))?;
            at = self.inode(e.1)?;
        }
        Ok(at)
    }
}

pub struct Ext4 {
    src: Source,
    block_size: u64,
    inodes_per_group: u32,
    inode_size: u64,
    desc_size: u64,
    first_data_block: u64,
}

impl Ext4 {
    /// Open an ext4 filesystem starting `offset` bytes into `path` (raw or
    /// Android sparse).
    pub fn open(path: &std::path::Path, offset: u64) -> io::Result<Ext4> {
        let mut src = Source::open(File::open(path)?, offset)?;
        let mut sb = [0u8; 1024];
        src.read_at(1024, &mut sb)?;
        if le16(&sb, 56) != EXT4_MAGIC {
            return Err(bad("not an ext2/3/4 filesystem"));
        }
        let incompat = le32(&sb, 96);
        let rev = le32(&sb, 76);
        Ok(Ext4 {
            src,
            block_size: 1024 << le32(&sb, 24),
            inodes_per_group: le32(&sb, 40),
            inode_size: if rev == 0 { 128 } else { le16(&sb, 88) as u64 },
            desc_size: if incompat & INCOMPAT_64BIT != 0 { le16(&sb, 254).max(32) as u64 } else { 32 },
            first_data_block: le32(&sb, 20) as u64,
        })
    }

    fn read(&mut self, off: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut v = vec![0; len];
        self.src.read_at(off, &mut v)?;
        Ok(v)
    }

    fn raw_inode(&mut self, ino: u32, len: usize) -> io::Result<Vec<u8>> {
        if ino == 0 {
            return Err(bad("inode 0"));
        }
        let (group, index) = ((ino - 1) / self.inodes_per_group, (ino - 1) % self.inodes_per_group);
        let d = self.read((self.first_data_block + 1) * self.block_size + group as u64 * self.desc_size, self.desc_size as usize)?;
        let mut table = le32(&d, 8) as u64;
        if self.desc_size >= 64 {
            table |= (le32(&d, 0x28) as u64) << 32;
        }
        self.read(table * self.block_size + index as u64 * self.inode_size, len)
    }

    pub fn inode(&mut self, ino: u32) -> io::Result<Inode> {
        let b = self.raw_inode(ino, 128)?;
        Ok(Inode {
            ino,
            mode: le16(&b, 0),
            uid: le16(&b, 2) as u32 | (le16(&b, 120) as u32) << 16,
            gid: le16(&b, 24) as u32 | (le16(&b, 122) as u32) << 16,
            size: le32(&b, 4) as u64 | (le32(&b, 108) as u64) << 32,
            flags: le32(&b, 32),
            block: b[40..100].try_into().unwrap(),
        })
    }

    /// What SELinux calls the file (its `security.selinux` attribute).
    pub fn label(&mut self, ino: u32) -> io::Result<Option<Vec<u8>>> {
        let b = self.raw_inode(ino, self.inode_size as usize)?;
        // Attributes are in the rest of the inode, or in a block of their own.
        if b.len() > 132 {
            let at = 128 + le16(&b, 128) as usize;
            if at + 4 <= b.len() && le32(&b, at) == 0xea02_0000 {
                if let Some(v) = selinux(&b[at + 4..], 0) {
                    return Ok(Some(v));
                }
            }
        }
        let block = le32(&b, 104) as u64 | (le16(&b, 118) as u64) << 32;
        if block == 0 {
            return Ok(None);
        }
        let b = self.read(block * self.block_size, self.block_size as usize)?;
        Ok(if le32(&b, 0) == 0xea02_0000 { selinux(&b, 32) } else { None })
    }

    /// The file's physical extents: (logical block, physical block, count).
    fn extents(&mut self, node: &[u8], out: &mut Vec<(u64, u64, u64)>, depth_left: u32) -> io::Result<()> {
        if le16(node, 0) != 0xf30a || depth_left == 0 {
            return Err(bad("bad extent header"));
        }
        let (n, depth) = (le16(node, 2) as usize, le16(node, 6));
        for i in 0..n {
            let e = &node[12 + i * 12..24 + i * 12];
            if depth == 0 {
                let len = le16(e, 4) as u64;
                let len = if len > 32768 { len - 32768 } else { len }; // (uninitialized: still zeros)
                let start = (le16(e, 6) as u64) << 32 | le32(e, 8) as u64;
                out.push((le32(e, 0) as u64, start, len));
            } else {
                let leaf = (le16(e, 8) as u64) << 32 | le32(e, 4) as u64;
                let child = self.read(leaf * self.block_size, self.block_size as usize)?;
                self.extents(&child, out, depth_left - 1)?;
            }
        }
        Ok(())
    }

    /// Classic block map: 12 direct, then single/double/triple indirect.
    fn block_map(&mut self, ino: &Inode, out: &mut Vec<(u64, u64, u64)>) -> io::Result<()> {
        let nblocks = ino.size.div_ceil(self.block_size);
        let mut logical = 0u64;
        let push = |out: &mut Vec<(u64, u64, u64)>, phys: u32, logical: &mut u64| {
            if phys != 0 {
                out.push((*logical, phys as u64, 1));
            }
            *logical += 1;
        };
        for i in 0..12 {
            if logical >= nblocks {
                return Ok(());
            }
            push(out, le32(&ino.block, i * 4), &mut logical);
        }
        let per = (self.block_size / 4) as usize;
        for (level, slot) in [(1u32, 12usize), (2, 13), (3, 14)] {
            let mut frontier = vec![le32(&ino.block, slot * 4)];
            for _ in 0..level {
                let mut next = Vec::new();
                for blk in frontier {
                    if blk == 0 {
                        next.extend(std::iter::repeat_n(0, per));
                        continue;
                    }
                    let b = self.read(blk as u64 * self.block_size, self.block_size as usize)?;
                    next.extend((0..per).map(|i| le32(&b, i * 4)));
                }
                frontier = next;
            }
            for p in frontier {
                if logical >= nblocks {
                    return Ok(());
                }
                push(out, p, &mut logical);
            }
        }
        Ok(())
    }

    /// Where a file's contents are, in order: (bytes into the image's
    /// partition, or `None` for zeros; length in whole blocks). `None` if they
    /// aren't in blocks of their own.
    #[allow(clippy::type_complexity)]
    pub fn places(&mut self, ino: &Inode) -> io::Result<Option<Vec<(Option<u64>, u64)>>> {
        if ino.flags & INLINE_DATA_FL != 0 || ino.flags & EXTENTS_FL == 0 {
            return Ok(None);
        }
        let mut ext = Vec::new();
        self.extents(&ino.block.clone(), &mut ext, 6)?;
        ext.sort();
        let (bs, mut at, mut out) = (self.block_size, 0, Vec::new());
        for (logical, phys, count) in ext {
            if logical > at {
                out.push((None, (logical - at) * bs));
            }
            at = logical + count;
            out.push((Some(phys * bs), count * bs));
        }
        let all = ino.size.div_ceil(bs);
        if all > at {
            out.push((None, (all - at) * bs));
        }
        Ok(Some(out))
    }

    /// A file's (or directory's, or long symlink's) contents.
    pub fn read_file(&mut self, ino: &Inode) -> io::Result<Vec<u8>> {
        let size = ino.size as usize;
        if ino.flags & INLINE_DATA_FL != 0 || (ino.kind() == S_IFLNK && size < 60 && ino.flags & EXTENTS_FL == 0) {
            return Ok(ino.block[..size.min(60)].to_vec());
        }
        let mut ext = Vec::new();
        if ino.flags & EXTENTS_FL != 0 {
            self.extents(&ino.block.clone(), &mut ext, 6)?;
        } else {
            self.block_map(ino, &mut ext)?;
        }
        let mut data = vec![0u8; size];
        let bs = self.block_size;
        for (logical, phys, count) in ext {
            let start = logical * bs;
            if start >= size as u64 {
                continue;
            }
            let len = (count * bs).min(size as u64 - start) as usize;
            let chunk = self.read(phys * bs, len)?;
            data[start as usize..start as usize + len].copy_from_slice(&chunk);
        }
        Ok(data)
    }

    /// Directory entries: (name, inode number), without `.` and `..`.
    pub fn read_dir(&mut self, dir: &Inode) -> io::Result<Vec<(String, u32)>> {
        let data = self.read_file(dir)?;
        let mut out = Vec::new();
        let mut p = 0;
        while p + 8 <= data.len() {
            let (ino, rec, nlen) = (le32(&data, p), le16(&data, p + 4) as usize, data[p + 6] as usize);
            if rec < 8 {
                break;
            }
            if ino != 0 && p + 8 + nlen <= data.len() {
                let name = String::from_utf8_lossy(&data[p + 8..p + 8 + nlen]).into_owned();
                if name != "." && name != ".." {
                    out.push((name, ino));
                }
            }
            p += rec;
        }
        Ok(out)
    }
}

/// `security.selinux` in a list of attributes that begins at `at`; the
/// values' places count from the start of `b`.
fn selinux(b: &[u8], mut at: usize) -> Option<Vec<u8>> {
    while at + 16 <= b.len() && le32(b, at) != 0 {
        let (len, value, size) = (b[at] as usize, le16(b, at + 2) as usize, le32(b, at + 8) as usize);
        if b[at + 1] == 6 && b.get(at + 16..at + 16 + len)? == b"selinux" {
            return b.get(value..value + size).map(<[u8]>::to_vec);
        }
        at += (16 + len).next_multiple_of(4);
    }
    None
}

impl Fs for Ext4 {
    fn root(&self) -> u32 {
        2
    }

    fn inode(&mut self, ino: u32) -> io::Result<Inode> {
        Ext4::inode(self, ino)
    }

    fn read_file(&mut self, ino: &Inode) -> io::Result<Vec<u8>> {
        Ext4::read_file(self, ino)
    }

    fn read_dir(&mut self, dir: &Inode) -> io::Result<Vec<(String, u32)>> {
        Ext4::read_dir(self, dir)
    }
}

/// A GPT partition: (name, byte offset, byte length).
pub type Partition = (String, u64, u64);

/// The partitions of a GPT disk image (empty if it has no GPT).
pub fn gpt_partitions(path: &std::path::Path) -> io::Result<Vec<Partition>> {
    let mut f = File::open(path)?;
    let mut h = [0u8; 92];
    f.seek(SeekFrom::Start(512))?;
    f.read_exact(&mut h)?;
    if &h[..8] != b"EFI PART" {
        return Ok(Vec::new());
    }
    let (lba, count, size) = (u64::from_le_bytes(h[72..80].try_into().unwrap()), le32(&h, 80) as usize, le32(&h, 84) as usize);
    let mut table = vec![0u8; count.min(256) * size];
    f.seek(SeekFrom::Start(lba * 512))?;
    f.read_exact(&mut table)?;
    let mut out = Vec::new();
    for e in table.chunks_exact(size) {
        if e[..16].iter().all(|&b| b == 0) {
            continue;
        }
        let (first, last) = (u64::from_le_bytes(e[32..40].try_into().unwrap()), u64::from_le_bytes(e[40..48].try_into().unwrap()));
        let name: Vec<u16> = e[56..128].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|&c| c != 0).collect();
        out.push((String::from_utf16_lossy(&name), first * 512, (last + 1 - first) * 512));
    }
    Ok(out)
}

/// The logical partitions inside an Android `super` partition starting at
/// `base` (dynamic partitions, "LP" metadata): (name, byte offset in the
/// file, length). Partitions made of several extents are not supported.
pub fn lp_partitions(path: &std::path::Path, base: u64) -> io::Result<Vec<Partition>> {
    let mut f = File::open(path)?;
    let mut geo = [0u8; 52];
    f.seek(SeekFrom::Start(base + 4096))?;
    f.read_exact(&mut geo)?;
    if le32(&geo, 0) != 0x616c_4467 {
        return Ok(Vec::new()); // no LP geometry
    }
    // Primary metadata, slot 0: after the reserved area and two geometry copies.
    let meta = base + 4096 + 2 * 4096;
    let mut h = [0u8; 128];
    f.seek(SeekFrom::Start(meta))?;
    f.read_exact(&mut h)?;
    if le32(&h, 0) != 0x4141_5030 && le32(&h, 0) != 0x414c_5030 {
        return Err(bad("bad LP metadata header"));
    }
    let (hsize, tsize) = (le32(&h, 8) as u64, le32(&h, 44) as usize);
    let mut t = vec![0u8; tsize];
    f.seek(SeekFrom::Start(meta + hsize))?;
    f.read_exact(&mut t)?;
    let desc = |i: usize| (le32(&h, i) as usize, le32(&h, i + 4) as usize, le32(&h, i + 8) as usize);
    let ((po, pn, ps), (eo, _, es)) = (desc(80), desc(92));
    let mut out = Vec::new();
    for i in 0..pn {
        let p = &t[po + i * ps..po + (i + 1) * ps];
        let name = String::from_utf8_lossy(&p[..36]).trim_end_matches('\0').to_string();
        let (first, count) = (le32(p, 40) as usize, le32(p, 44) as usize);
        if count != 1 {
            continue; // empty, or several extents
        }
        let e = &t[eo + first * es..eo + (first + 1) * es];
        let sectors = u64::from_le_bytes(e[0..8].try_into().unwrap());
        let (ty, data) = (le32(e, 8), u64::from_le_bytes(e[12..20].try_into().unwrap()));
        if ty == 0 {
            out.push((name, base + data * 512, sectors * 512));
        }
    }
    Ok(out)
}

/// Where an uncompressed (stored) member of a zip file lies: (offset,
/// length). APEX packages store their filesystem `apex_payload.img` this
/// way so it can be mounted in place.
pub fn zip_stored(path: &std::path::Path, member: &str) -> io::Result<Option<(u64, u64)>> {
    match zip_entry(path, member)? {
        Some((0, off, len, _)) => Ok(Some((off, len))),
        Some(_) => Err(bad("zip member is compressed")),
        None => Ok(None),
    }
}

/// The contents of a zip member, stored or deflated (a compressed APEX's
/// `original_apex`).
pub fn zip_member(path: &std::path::Path, member: &str) -> io::Result<Option<Vec<u8>>> {
    let Some((method, off, csize, usize_)) = zip_entry(path, member)? else { return Ok(None) };
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(off))?;
    let mut data = vec![0u8; csize as usize];
    f.read_exact(&mut data)?;
    match method {
        0 => Ok(Some(data)),
        8 => {
            let out = crate::inflate::inflate(&data, usize_ as usize)?;
            if out.len() as u64 != usize_ {
                return Err(bad("zip member size mismatch"));
            }
            Ok(Some(out))
        }
        m => Err(bad(&format!("zip compression method {m}"))),
    }
}

/// A zip member's (method, data offset, compressed size, size).
fn zip_entry(path: &std::path::Path, member: &str) -> io::Result<Option<(u16, u64, u64, u64)>> {
    let mut f = File::open(path)?;
    let len = f.seek(SeekFrom::End(0))?;
    let tail = len.min(65_557);
    let mut t = vec![0u8; tail as usize];
    f.seek(SeekFrom::Start(len - tail))?;
    f.read_exact(&mut t)?;
    let Some(e) = (0..t.len().saturating_sub(21)).rev().find(|&i| le32(&t, i) == 0x0605_4b50) else {
        return Ok(None);
    };
    let (count, cd_size, cd_off) = (le16(&t, e + 10) as usize, le32(&t, e + 12) as usize, le32(&t, e + 16) as u64);
    let mut cd = vec![0u8; cd_size];
    f.seek(SeekFrom::Start(cd_off))?;
    f.read_exact(&mut cd)?;
    let mut p = 0;
    for _ in 0..count {
        if p + 46 > cd.len() || le32(&cd, p) != 0x0201_4b50 {
            break;
        }
        let (method, csize, size) = (le16(&cd, p + 10), le32(&cd, p + 20) as u64, le32(&cd, p + 24) as u64);
        let (nlen, xlen, clen) = (le16(&cd, p + 28) as usize, le16(&cd, p + 30) as usize, le16(&cd, p + 32) as usize);
        let local = le32(&cd, p + 42) as u64;
        if &cd[p + 46..p + 46 + nlen] == member.as_bytes() {
            let mut lh = [0u8; 30];
            f.seek(SeekFrom::Start(local))?;
            f.read_exact(&mut lh)?;
            let data = local + 30 + le16(&lh, 26) as u64 + le16(&lh, 28) as u64;
            return Ok(Some((method, data, csize, size)));
        }
        p += 46 + nlen + xlen + clen;
    }
    Ok(None)
}

/// Every partition in an image: GPT partitions, plus the logical ones
/// inside a `super` partition.
pub fn partitions(path: &std::path::Path) -> io::Result<Vec<Partition>> {
    let mut all = gpt_partitions(path)?;
    if all.is_empty() {
        all = lp_partitions(path, 0)?; // a bare super image
    } else if let Some(s) = all.iter().find(|p| p.0 == "super").cloned() {
        all.extend(lp_partitions(path, s.1)?);
    }
    Ok(all)
}

/// Open the filesystem in an image file: a bare one, the one in an APEX
/// package, or partition `part` (default: the first that can be read).
pub fn open_image(path: &std::path::Path, part: Option<&str>) -> io::Result<Box<dyn Fs>> {
    let open = |offset: u64| -> io::Result<Box<dyn Fs>> {
        match Ext4::open(path, offset) {
            Ok(fs) => Ok(Box::new(fs)),
            Err(not_ext4) => {
                let mut src = Source::open(File::open(path)?, offset)?;
                let mut magic = [0u8; 4];
                src.read_at(1024, &mut magic)?;
                if magic != crate::erofs::MAGIC.to_le_bytes() {
                    return Err(not_ext4);
                }
                Ok(Box::new(crate::erofs::Erofs::open(src)?))
            }
        }
    };
    if let Some((off, _)) = zip_stored(path, "apex_payload.img")? {
        return open(off);
    }
    let parts = partitions(path)?;
    if parts.is_empty() {
        return open(0);
    }
    match part {
        Some(n) => open(parts.iter().find(|p| p.0 == n).ok_or_else(|| bad(&format!("no partition {n:?}")))?.1),
        None => parts.iter().find_map(|p| open(p.1).ok()).ok_or_else(|| bad("no partition with a known filesystem")),
    }
}

/// Copy the tree at `from` (inside the image) to host directory `to`.
/// Symlinks become host symlinks when the host allows it, else they are
/// listed in `<to>/.symlinks` ("path -> target" lines). Returns (files,
/// directories, symlinks).
pub fn extract(fs: &mut dyn Fs, from: &str, to: &std::path::Path) -> io::Result<(usize, usize, usize)> {
    let mut counts = (0, 0, 0);
    let mut fallback = String::new();
    let root = fs.lookup(from)?;
    std::fs::create_dir_all(to)?;
    // Owners and permissions the host can't keep, where they differ from
    // what HyperFluid reports by default (root, 0755): see `vfs::META_TABLE`.
    let mut meta = String::new();
    let mut note = |g: &str, n: &Inode| {
        let perm = n.mode as u32 & 0o7777;
        if n.uid != 0 || n.gid != 0 || perm != 0o755 {
            let g = if g.is_empty() { "/" } else { g };
            meta.push_str(&format!("{g} {} {} {perm:o}\n", n.uid, n.gid));
        }
    };
    note("", &root);
    let mut stack = vec![(root, to.to_path_buf(), String::new())];
    while let Some((dir, host, gpath)) = stack.pop() {
        counts.1 += 1;
        for (name, ino) in fs.read_dir(&dir)? {
            if name.contains(['\\', ':', '\0']) || name.contains('/') {
                continue; // not representable (or unsafe) on the host
            }
            let node = fs.inode(ino)?;
            let path = host.join(&name);
            let g = format!("{gpath}/{name}");
            if node.kind() != S_IFLNK {
                note(&g, &node);
            }
            match node.kind() {
                S_IFDIR => {
                    std::fs::create_dir_all(&path)?;
                    stack.push((node, path, g));
                }
                S_IFREG => {
                    std::fs::write(&path, fs.read_file(&node)?)?;
                    counts.0 += 1;
                }
                S_IFLNK => {
                    let target = String::from_utf8_lossy(&fs.read_file(&node)?).into_owned();
                    let _ = std::fs::remove_file(&path);
                    if make_symlink(&target, &path).is_err() {
                        fallback.push_str(&format!("{g} -> {target}\n"));
                    }
                    counts.2 += 1;
                }
                _ => {} // devices, fifos, sockets: not in system images
            }
        }
    }
    if !fallback.is_empty() {
        std::fs::write(to.join(".symlinks"), fallback)?;
    }
    if !meta.is_empty() {
        std::fs::write(to.join(crate::vfs::META_TABLE), meta)?;
    }
    Ok(counts)
}

#[cfg(windows)]
fn make_symlink(target: &str, link: &std::path::Path) -> io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

#[cfg(unix)]
fn make_symlink(target: &str, link: &std::path::Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}
