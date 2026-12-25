//! Writes PNG pictures (24 bits of color). Packed simply: rows as changes
//! from the one above, and runs of the same byte.

fn crc(data: &[u8], mut c: u32) -> u32 {
    for b in data {
        c ^= *b as u32;
        for _ in 0..8 {
            c = c >> 1 ^ if c & 1 != 0 { 0xedb8_8320 } else { 0 };
        }
    }
    c
}

/// Bits, the lowest first.
#[derive(Default)]
struct Bits {
    out: Vec<u8>,
    now: u32,
    n: u32,
}

impl Bits {
    fn put(&mut self, v: u32, n: u32) {
        self.now |= v << self.n;
        self.n += n;
        while self.n >= 8 {
            self.out.push(self.now as u8);
            self.now >>= 8;
            self.n -= 8;
        }
    }

    /// A symbol of DEFLATE's fixed code (its bits go the other way round).
    fn symbol(&mut self, s: u32) {
        let (code, n) = match s {
            0..=143 => (0x30 + s, 8),
            144..=255 => (0x190 + s - 144, 9),
            256..=279 => (s - 256, 7),
            _ => (0xc0 + s - 280, 8),
        };
        self.put(code.reverse_bits() >> (32 - n), n);
    }
}

fn deflate(data: &[u8]) -> Vec<u8> {
    let mut b = Bits { out: vec![0x78, 0x01], ..Default::default() };
    b.put(0b011, 3); // the last block, with the fixed code
    let mut i = 0;
    while i < data.len() {
        b.symbol(data[i] as u32);
        let run = data[i + 1..].iter().take_while(|x| **x == data[i]).count();
        i += 1;
        for _ in 0..run / 258 {
            b.symbol(285); // 258 bytes, from 1 back
            b.put(0, 5);
            i += 258;
        }
    }
    b.symbol(256);
    b.put(0, 7);
    let (mut s1, mut s2) = (1u32, 0u32);
    for d in data.chunks(5000) {
        for x in d {
            s1 += *x as u32;
            s2 += s1;
        }
        (s1, s2) = (s1 % 65521, s2 % 65521);
    }
    b.out.extend((s2 << 16 | s1).to_be_bytes());
    b.out
}

pub fn write(w: usize, h: usize, rgb: &[u8]) -> Vec<u8> {
    let row = w * 3;
    let mut raw = Vec::with_capacity((row + 1) * h);
    for y in 0..h {
        let now = &rgb[y * row..][..row];
        raw.push(2); // changes from the row above
        match y {
            0 => raw.extend_from_slice(now),
            _ => raw.extend(now.iter().zip(&rgb[(y - 1) * row..]).map(|(a, b)| a.wrapping_sub(*b))),
        }
    }
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut head = [w as u32, h as u32].map(u32::to_be_bytes).concat();
    head.extend([8, 2, 0, 0, 0]);
    for (name, data) in [(b"IHDR", head), (b"IDAT", deflate(&raw)), (b"IEND", vec![])] {
        out.extend((data.len() as u32).to_be_bytes());
        out.extend(name);
        out.extend(&data);
        out.extend((!crc(&data, crc(name, !0))).to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_picture_comes_back() {
        let (w, h) = (300usize, 7usize);
        let rgb: Vec<u8> = (0..w * h * 3).map(|i| if i % 900 < 600 { 200 } else { (i * 7) as u8 }).collect();
        let png = super::write(w, h, &rgb);
        let n = u32::from_be_bytes(png[33..37].try_into().unwrap()) as usize;
        let raw = crate::inflate::inflate(&png[41 + 2..41 + n - 4], (w * 3 + 1) * h).unwrap();
        let mut back = vec![0u8; rgb.len()];
        for y in 0..h {
            for x in 0..w * 3 {
                let up = if y > 0 { back[(y - 1) * w * 3 + x] } else { 0 };
                back[y * w * 3 + x] = raw[y * (w * 3 + 1) + 1 + x].wrapping_add(up);
            }
        }
        assert!(back == rgb);
    }
}
