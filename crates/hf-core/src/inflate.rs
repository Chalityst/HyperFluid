//! DEFLATE decompression (RFC 1951), for compressed zip members such as
//! the `original_apex` inside Android's compressed APEX packages (`.capex`).

use std::io;

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("deflate: {what}"))
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u64,
    n: u32,
}

impl Bits<'_> {
    fn need(&mut self, n: u32) -> io::Result<()> {
        while self.n < n {
            let b = *self.data.get(self.pos).ok_or_else(|| bad("truncated"))?;
            self.pos += 1;
            self.bit |= (b as u64) << self.n;
            self.n += 8;
        }
        Ok(())
    }

    /// Up to `n` bits without consuming them (fewer at the end of input).
    fn peek(&mut self, n: u32) -> u32 {
        while self.n < n && self.pos < self.data.len() {
            self.bit |= (self.data[self.pos] as u64) << self.n;
            self.pos += 1;
            self.n += 8;
        }
        (self.bit & ((1 << n) - 1)) as u32
    }

    fn get(&mut self, n: u32) -> io::Result<u32> {
        if n == 0 {
            return Ok(0);
        }
        self.need(n)?;
        let v = (self.bit & ((1 << n) - 1)) as u32;
        self.bit >>= n;
        self.n -= n;
        Ok(v)
    }

    /// Drop to a byte boundary.
    fn align(&mut self) {
        let r = self.n % 8;
        self.bit >>= r;
        self.n -= r;
    }
}

/// Codes up to this many bits decode with one table lookup.
const FAST: u32 = 10;

/// A canonical Huffman code: symbols by (length, value), plus a table
/// indexed by the next `FAST` input bits: (symbol, length), length 0 for
/// longer codes.
struct Huff {
    counts: [u16; 16],
    symbols: Vec<u16>,
    fast: Vec<(u16, u8)>,
}

impl Huff {
    fn new(lengths: &[u8]) -> io::Result<Huff> {
        let mut counts = [0u16; 16];
        for &l in lengths {
            counts[l as usize] += 1;
        }
        counts[0] = 0;
        let mut offs = [0u16; 16];
        for i in 1..16 {
            offs[i] = offs[i - 1] + counts[i - 1];
        }
        let mut symbols = vec![0u16; lengths.len()];
        for (s, &l) in lengths.iter().enumerate() {
            if l != 0 {
                symbols[offs[l as usize] as usize] = s as u16;
                offs[l as usize] += 1;
            }
        }
        // Canonical codes, in symbol order within each length; input bits
        // come most significant first, so table indexes are reversed.
        let mut fast = vec![(0u16, 0u8); 1 << FAST];
        let mut next = [0u32; 16];
        let mut code = 0u32;
        for len in 1..16 {
            code = (code + counts[len - 1] as u32) << 1;
            next[len] = code;
        }
        for (s, &l) in lengths.iter().enumerate() {
            let l = l as u32;
            if l == 0 {
                continue;
            }
            let c = next[l as usize];
            next[l as usize] += 1;
            if l <= FAST {
                let rev = c.reverse_bits() >> (32 - l);
                let mut i = rev;
                while i < 1 << FAST {
                    fast[i as usize] = (s as u16, l as u8);
                    i += 1 << l;
                }
            }
        }
        Ok(Huff { counts, symbols, fast })
    }

    fn decode(&self, b: &mut Bits) -> io::Result<u16> {
        let (sym, len) = self.fast[b.peek(FAST) as usize];
        if len != 0 && len as u32 <= b.n {
            b.bit >>= len;
            b.n -= len as u32;
            return Ok(sym);
        }
        self.decode_slow(b)
    }

    fn decode_slow(&self, b: &mut Bits) -> io::Result<u16> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= b.get(1)? as i32;
            let count = self.counts[len] as i32;
            if code - count < first {
                return Ok(self.symbols[(index + code - first) as usize]);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(bad("bad code"))
    }
}

const LEN_BASE: [u16; 29] = [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const LEN_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DIST_BASE: [u16; 30] = [1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577];
const DIST_EXTRA: [u8; 30] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];

/// Decompress a raw DEFLATE stream. `size_hint` preallocates the output.
pub fn inflate(data: &[u8], size_hint: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(size_hint);
    let mut b = Bits { data, pos: 0, bit: 0, n: 0 };
    let fixed = {
        let mut l = [0u8; 288];
        l[..144].fill(8);
        l[144..256].fill(9);
        l[256..280].fill(7);
        l[280..].fill(8);
        (Huff::new(&l)?, Huff::new(&[5; 30])?)
    };
    loop {
        let last = b.get(1)?;
        match b.get(2)? {
            0 => {
                b.align();
                let (len, nlen) = (b.get(16)?, b.get(16)?);
                if len != !nlen & 0xffff {
                    return Err(bad("stored length"));
                }
                // The bit buffer is byte aligned and empty after 32 bits.
                let end = b.pos + len as usize;
                out.extend_from_slice(data.get(b.pos..end).ok_or_else(|| bad("truncated"))?);
                b.pos = end;
            }
            1 => block(&mut b, &mut out, &fixed.0, &fixed.1)?,
            2 => {
                let (hlit, hdist, hclen) = (b.get(5)? as usize + 257, b.get(5)? as usize + 1, b.get(4)? as usize + 4);
                const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
                let mut cl = [0u8; 19];
                for &i in &ORDER[..hclen] {
                    cl[i] = b.get(3)? as u8;
                }
                let ch = Huff::new(&cl)?;
                let mut lens = vec![0u8; hlit + hdist];
                let mut i = 0;
                while i < lens.len() {
                    let sym = ch.decode(&mut b)?;
                    let (val, rep) = match sym {
                        0..=15 => (sym as u8, 1),
                        16 => (*lens.get(i.wrapping_sub(1)).ok_or_else(|| bad("repeat"))?, 3 + b.get(2)? as usize),
                        17 => (0, 3 + b.get(3)? as usize),
                        _ => (0, 11 + b.get(7)? as usize),
                    };
                    if i + rep > lens.len() {
                        return Err(bad("lengths"));
                    }
                    lens[i..i + rep].fill(val);
                    i += rep;
                }
                block(&mut b, &mut out, &Huff::new(&lens[..hlit])?, &Huff::new(&lens[hlit..])?)?;
            }
            _ => return Err(bad("block type")),
        }
        if last == 1 {
            return Ok(out);
        }
    }
}

fn block(b: &mut Bits, out: &mut Vec<u8>, lit: &Huff, dist: &Huff) -> io::Result<()> {
    loop {
        let sym = lit.decode(b)? as usize;
        match sym {
            0..=255 => out.push(sym as u8),
            256 => return Ok(()),
            _ => {
                let i = sym - 257;
                if i >= 29 {
                    return Err(bad("length symbol"));
                }
                let len = LEN_BASE[i] as usize + b.get(LEN_EXTRA[i] as u32)? as usize;
                let d = dist.decode(b)? as usize;
                if d >= 30 {
                    return Err(bad("distance symbol"));
                }
                let dist = DIST_BASE[d] as usize + b.get(DIST_EXTRA[d] as u32)? as usize;
                if dist > out.len() {
                    return Err(bad("distance"));
                }
                let start = out.len() - dist;
                if dist >= len {
                    out.extend_from_within(start..start + len);
                } else {
                    for k in 0..len {
                        out.push(out[start + k]);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_and_fixed_blocks() {
        // A stored block: "hi".
        assert_eq!(inflate(&[0x01, 0x02, 0x00, 0xfd, 0xff, b'h', b'i'], 0).unwrap(), b"hi");
        // zlib's raw deflate of "hello hello hello hello" (fixed Huffman,
        // with an overlapping back-reference).
        let d = [0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x27, 0x01];
        assert_eq!(inflate(&d, 0).unwrap(), b"hello hello hello hello");
    }

    #[test]
    fn dynamic_block() {
        // zlib (level 9, raw) of 400 skewed pseudo-random letters: a block
        // with its own Huffman codes.
        let hex = "3d50810dc440089a15d0fd5778c0eb374da30501e58000a87cfc128206501a2d36c81408898f3d4ae5d9fcdf838b1a2ac55dc0d92a5256fd7b8c01f7ea28235472a87d9e42e55771bf4c898138c770f1e4a6c51721211534214feef6a957ed9d84b75e2b23f2969ccaf32de3cd6be51ba85bf600bbc1339a20ee2bb6558d851bec3fcd3756feadd41b9869f1e1def93039c71d023f";
        let d: Vec<u8> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect();
        let mut x: u32 = 1;
        let want: Vec<u8> = (0..400)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345) & 0x7fff_ffff;
                b"aaaaaaabbbbccde"[((x >> 16) % 15) as usize]
            })
            .collect();
        assert_eq!(inflate(&d, 0).unwrap(), want);
    }
}
