//! Guest physical memory: one flat, little-endian RAM region.
//!
//! Accesses return `Err(addr)` with the faulting address when out of range;
//! the machine turns that into a [`crate::Fault`] carrying the PC.
//!
//! RAM is allocated zeroed, so the host only commits pages the guest touches.
//! Written pages are tracked so [`Memory::fork`] copies just those (a cheap
//! stand-in for copy-on-write until there is an MMU).

const PAGE_SHIFT: u32 = 12;

pub struct Memory {
    base: u64,
    data: Vec<u8>,
    /// One flag per 4 KiB page: set once the page has been written.
    touched: Vec<bool>,
}

impl Memory {
    pub fn new(base: u64, size: usize) -> Self {
        Self { base, data: vec![0; size], touched: vec![false; size.div_ceil(1 << PAGE_SHIFT)] }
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
    pub fn fork(&self) -> Memory {
        let mut m = Memory::new(self.base, self.data.len());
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
        let off = addr.wrapping_sub(self.base);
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
