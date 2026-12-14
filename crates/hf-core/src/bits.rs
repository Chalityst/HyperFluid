//! Small bit-twiddling helpers shared by the decoder and executor.

/// Extract bits `hi..=lo` of `x`.
#[inline(always)]
pub fn bits(x: u32, hi: u32, lo: u32) -> u32 {
    (x >> lo) & ((1u32 << (hi - lo + 1)) - 1)
}

/// Test bit `n` of `x`.
#[inline(always)]
pub fn bit(x: u32, n: u32) -> bool {
    (x >> n) & 1 != 0
}

/// Sign-extend the low `width` bits of `v`.
#[inline(always)]
pub fn sext(v: u64, width: u32) -> i64 {
    let s = 64 - width;
    ((v << s) as i64) >> s
}

/// Truncate to 32 bits when `sf` is false (W-register semantics).
#[inline(always)]
pub fn wr(sf: bool, v: u64) -> u64 {
    if sf {
        v
    } else {
        v as u32 as u64
    }
}

#[inline(always)]
fn ones(n: u32) -> u64 {
    if n >= 64 {
        u64::MAX
    } else {
        (1u64 << n) - 1
    }
}

#[inline(always)]
fn replicate(mut v: u64, mut esize: u32) -> u64 {
    while esize < 64 {
        v |= v << esize;
        esize *= 2;
    }
    v
}

/// ARM `DecodeBitMasks`: returns `(wmask, tmask)`, or `None` for reserved encodings.
/// `immediate` selects the logical-immediate rules (all-ones element is reserved).
pub fn decode_bit_masks(n: u32, imms: u32, immr: u32, immediate: bool, sf: bool) -> Option<(u64, u64)> {
    let combined = (n << 6) | (!imms & 0x3f);
    if combined == 0 {
        return None;
    }
    let len = 31 - combined.leading_zeros();
    if len < 1 {
        return None;
    }
    let esize = 1u32 << len;
    let levels = esize - 1;
    if immediate && (imms & levels) == levels {
        return None;
    }
    let s = imms & levels;
    let r = immr & levels;
    let d = s.wrapping_sub(r) & levels;
    let emask = ones(esize);
    let welem = ones(s + 1);
    let telem = ones(d + 1);
    let rot = if r == 0 {
        welem
    } else {
        ((welem >> r) | (welem << (esize - r))) & emask
    };
    let dm = if sf { u64::MAX } else { 0xffff_ffff };
    Some((replicate(rot, esize) & dm, replicate(telem, esize) & dm))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmask_immediates() {
        // and x0, x1, #0xff
        assert_eq!(decode_bit_masks(1, 7, 0, true, true).unwrap().0, 0xff);
        // 0x5555...: N=0 immr=0 imms=0b111100
        assert_eq!(decode_bit_masks(0, 0b111100, 0, true, true).unwrap().0, 0x5555_5555_5555_5555);
        // 0xffff0000_ffff0000 rotated: N=0, esize 32, s=15, r=16
        assert_eq!(decode_bit_masks(0, 15, 16, true, true).unwrap().0, 0xffff_0000_ffff_0000);
        // all-ones is reserved for logical immediates
        assert!(decode_bit_masks(1, 63, 0, true, true).is_none());
    }

    #[test]
    fn sign_extend() {
        assert_eq!(sext(0x1ff, 9), -1);
        assert_eq!(sext(0x0ff, 9), 255);
    }
}
