//! eBPF objects, for the `bpf()` system call.
//!
//! Android loads its BPF programs and maps at boot (`bpfloader`) and pins
//! them under `/sys/fs/bpf`; daemons such as `netd` then open the pinned
//! maps and read and write them. HyperFluid keeps maps as real data
//! structures with the kernel's semantics (hash and array kinds, per-CPU
//! variants with this machine's one CPU, ring buffers that can be mapped).
//! Programs are accepted and kept, but never run: nothing in HyperFluid
//! has a packet path or tracepoints to attach them to yet.

use crate::memory::{Shm, ShmRef};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};

const EINVAL: i64 = 22;
const ENOENT: i64 = 2;
const EEXIST: i64 = 17;
const E2BIG: i64 = 7;
const EPERM: i64 = 1;

const PAGE: usize = 4096;

// Map types.
pub const MAP_ARRAY: u32 = 2;
pub const MAP_PROG_ARRAY: u32 = 3;
pub const MAP_PERF_EVENT_ARRAY: u32 = 4;
pub const MAP_PERCPU_HASH: u32 = 5;
pub const MAP_PERCPU_ARRAY: u32 = 6;
pub const MAP_CGROUP_ARRAY: u32 = 8;
pub const MAP_LRU_HASH: u32 = 9;
pub const MAP_LRU_PERCPU_HASH: u32 = 10;
pub const MAP_LPM_TRIE: u32 = 11;
pub const MAP_ARRAY_OF_MAPS: u32 = 12;
pub const MAP_DEVMAP: u32 = 14;
pub const MAP_DEVMAP_HASH: u32 = 25;
pub const MAP_RINGBUF: u32 = 27;
/// Values kept with the kernel's own objects (sockets, inodes, tasks,
/// cgroups), one per object: `max_entries` is 0.
const MAP_STORAGE: [u32; 6] = [19, 21, 24, 28, 29, 32];
/// Queues, stacks and bloom filters: maps without keys.
const MAP_KEYLESS: [u32; 3] = [22, 23, 30];

// Update flags.
const BPF_NOEXIST: u64 = 1;
const BPF_EXIST: u64 = 2;
/// Map flag: userspace writes are refused (`BPF_F_RDONLY_PROG` is the
/// program side and doesn't matter here).
const BPF_F_RDONLY: u32 = 1 << 3;
/// Programs can't write the map (the kernel sets it on device maps).
const BPF_F_RDONLY_PROG: u32 = 1 << 7;

/// An array userspace may map (`BPF_F_MMAPABLE`).
const BPF_F_MMAPABLE: u32 = 1 << 10;

/// CPUs a per-CPU value has a slot for (HyperFluid runs one).
pub const NR_CPUS: usize = 1;

thread_local! {
    static NEXT_ID: Cell<u32> = const { Cell::new(1) };
}

fn next_id() -> u32 {
    NEXT_ID.with(|n| {
        let id = n.get();
        n.set(id + 1);
        id
    })
}

pub struct Map {
    pub ty: u32,
    pub key_size: u32,
    pub value_size: u32,
    pub max_entries: u32,
    pub flags: u32,
    pub name: [u8; 16],
    pub id: u32,
    frozen: bool,
    data: BTreeMap<Vec<u8>, Vec<u8>>,
    /// A ring buffer's pages: consumer page, producer page, then the data
    /// (twice, as Linux maps it: a record that wraps reads on).
    pub ring: Option<ShmRef>,
    /// A mappable array's values, 8 bytes aligned.
    pages: Option<ShmRef>,
}

impl Map {
    pub fn new(ty: u32, key_size: u32, value_size: u32, max_entries: u32, flags: u32, name: [u8; 16]) -> Result<Map, i64> {
        if (max_entries == 0) != MAP_STORAGE.contains(&ty) {
            return Err(EINVAL);
        }
        let ring = if ty == MAP_RINGBUF {
            let n = max_entries as usize;
            if key_size != 0 || value_size != 0 || !n.is_power_of_two() || !n.is_multiple_of(PAGE) {
                return Err(EINVAL);
            }
            Some(Shm::new(2 * PAGE + 2 * n, "bpf_ringbuf"))
        } else {
            if value_size == 0 || (key_size == 0) != MAP_KEYLESS.contains(&ty) || key_size > 512 || value_size > 1 << 20 {
                return Err(EINVAL);
            }
            if Self::is_array_type(ty) && key_size != 4 {
                return Err(EINVAL);
            }
            None
        };
        let flags = if matches!(ty, MAP_DEVMAP | MAP_DEVMAP_HASH) { flags | BPF_F_RDONLY_PROG } else { flags };
        let mut m = Map { ty, key_size, value_size, max_entries, flags, name, id: next_id(), frozen: false, data: BTreeMap::new(), ring, pages: None };
        if flags & BPF_F_MMAPABLE != 0 {
            if ty != MAP_ARRAY {
                return Err(EINVAL);
            }
            let len = m.stride().checked_mul(max_entries as usize).filter(|&n| n <= 1 << 30).ok_or(E2BIG)?;
            m.pages = Some(Shm::new(len.next_multiple_of(PAGE), "bpf_map"));
        }
        Ok(m)
    }

    /// What `mmap` of the map shows, if it can be mapped.
    pub fn mapped(&self) -> Option<ShmRef> {
        self.ring.clone().or_else(|| self.pages.clone())
    }

    /// Bytes from one value of a mappable array to the next.
    fn stride(&self) -> usize {
        (self.value_size as usize).next_multiple_of(8)
    }

    fn is_array_type(ty: u32) -> bool {
        matches!(ty, MAP_ARRAY | MAP_PROG_ARRAY | MAP_PERF_EVENT_ARRAY | MAP_PERCPU_ARRAY | MAP_CGROUP_ARRAY | MAP_ARRAY_OF_MAPS | MAP_DEVMAP)
    }

    fn is_array(&self) -> bool {
        Self::is_array_type(self.ty)
    }

    fn per_cpu(&self) -> bool {
        matches!(self.ty, MAP_PERCPU_HASH | MAP_PERCPU_ARRAY | MAP_LRU_PERCPU_HASH)
    }

    /// Bytes of a value as userspace sees it (per-CPU values: one 8-byte
    /// aligned slot per CPU).
    pub fn user_value_size(&self) -> usize {
        if self.per_cpu() {
            (self.value_size as usize).next_multiple_of(8) * NR_CPUS
        } else {
            self.value_size as usize
        }
    }

    fn index(&self, key: &[u8]) -> Option<u32> {
        let i = u32::from_le_bytes(key[..4].try_into().ok()?);
        (i < self.max_entries).then_some(i)
    }

    pub fn lookup(&self, key: &[u8]) -> Result<Vec<u8>, i64> {
        if self.ring.is_some() {
            return Err(EINVAL);
        }
        if self.is_array() {
            let i = self.index(key).ok_or(ENOENT)?;
            if let Some(p) = &self.pages {
                let mut v = vec![0; self.value_size as usize];
                p.borrow().read_at(i as usize * self.stride(), &mut v);
                return Ok(v);
            }
            return Ok(self.data.get(key).cloned().unwrap_or_else(|| vec![0; self.user_value_size()]));
        }
        if self.ty == MAP_LPM_TRIE {
            return self.longest_prefix(key).ok_or(ENOENT);
        }
        self.data.get(key).cloned().ok_or(ENOENT)
    }

    /// A longest-prefix-match lookup. Keys are a prefix length in bits
    /// (u32), then the data, most significant bit first.
    fn longest_prefix(&self, key: &[u8]) -> Option<Vec<u8>> {
        let bits = |k: &[u8]| (u32::from_le_bytes(k[..4].try_into().unwrap()) as usize).min(8 * (k.len() - 4));
        let matches = |k: &[u8]| {
            let n = bits(k);
            let (whole, rest) = (4 + n / 8, n % 8);
            n <= bits(key) && k[4..whole] == key[4..whole] && (rest == 0 || (k[whole] ^ key[whole]) >> (8 - rest) == 0)
        };
        self.data.iter().filter(|(k, _)| matches(k)).max_by_key(|(k, _)| bits(k)).map(|(_, v)| v.clone())
    }

    pub fn update(&mut self, key: &[u8], value: &[u8], flags: u64) -> Result<(), i64> {
        if self.ring.is_some() || flags & 0xff > BPF_EXIST {
            return Err(EINVAL);
        }
        if self.frozen || self.flags & BPF_F_RDONLY != 0 {
            return Err(EPERM);
        }
        if self.is_array() {
            let i = self.index(key).ok_or(E2BIG)?;
            if flags & 0xff == BPF_NOEXIST {
                return Err(EEXIST); // array slots always exist
            }
            if let Some(p) = &self.pages {
                p.borrow_mut().write_at(i as usize * self.stride(), value);
                return Ok(());
            }
        } else {
            let exists = self.data.contains_key(key);
            match flags & 0xff {
                BPF_NOEXIST if exists => return Err(EEXIST),
                BPF_EXIST if !exists => return Err(ENOENT),
                _ => {}
            }
            if !exists && self.data.len() >= self.max_entries as usize && !MAP_STORAGE.contains(&self.ty) {
                if matches!(self.ty, MAP_LRU_HASH | MAP_LRU_PERCPU_HASH) {
                    // (Recency isn't tracked: the smallest key goes.)
                    let k = self.data.keys().next().cloned().unwrap();
                    self.data.remove(&k);
                } else {
                    return Err(E2BIG);
                }
            }
        }
        self.data.insert(key.to_vec(), value.to_vec());
        Ok(())
    }

    pub fn delete(&mut self, key: &[u8]) -> Result<(), i64> {
        if self.is_array() || self.ring.is_some() {
            return Err(EINVAL);
        }
        if self.frozen || self.flags & BPF_F_RDONLY != 0 {
            return Err(EPERM);
        }
        self.data.remove(key).map(|_| ()).ok_or(ENOENT)
    }

    /// The key after `key` (the first key for `None` or a missing key).
    pub fn next_key(&self, key: Option<&[u8]>) -> Result<Vec<u8>, i64> {
        if self.ring.is_some() {
            return Err(EINVAL);
        }
        if self.is_array() {
            let next = match key.and_then(|k| self.index(k)) {
                Some(i) => i + 1,
                None => 0,
            };
            return if next < self.max_entries { Ok(next.to_le_bytes().to_vec()) } else { Err(ENOENT) };
        }
        let mut it = match key {
            Some(k) if self.data.contains_key(k) => self.data.range::<[u8], _>((std::ops::Bound::Excluded(k), std::ops::Bound::Unbounded)),
            _ => self.data.range::<[u8], _>(..),
        };
        it.next().map(|(k, _)| k.clone()).ok_or(ENOENT)
    }

    pub fn freeze(&mut self) {
        self.frozen = true;
    }

    /// `struct bpf_map_info`.
    pub fn info(&self) -> Vec<u8> {
        let mut b = vec![0u8; 88];
        for (i, v) in [self.ty, self.id, self.key_size, self.value_size, self.max_entries, self.flags].iter().enumerate() {
            b[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        b[24..40].copy_from_slice(&self.name);
        b
    }
}

pub struct Prog {
    pub ty: u32,
    pub id: u32,
    pub name: [u8; 16],
    pub insns: u32,
    pub tag: [u8; 8],
}

impl Prog {
    pub fn new(ty: u32, insns: &[u8], name: [u8; 16]) -> Prog {
        // The tag is a hash of the instructions (the kernel's is SHA-1).
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in insns {
            h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
        Prog { ty, id: next_id(), name, insns: (insns.len() / 8) as u32, tag: h.to_be_bytes() }
    }

    /// `struct bpf_prog_info` (its leading fields).
    pub fn info(&self) -> Vec<u8> {
        let mut b = vec![0u8; 88];
        b[0..4].copy_from_slice(&self.ty.to_le_bytes());
        b[4..8].copy_from_slice(&self.id.to_le_bytes());
        b[8..16].copy_from_slice(&self.tag);
        // jited_prog_len: programs are never run here (there are no packets),
        // but Android's loader stops the boot over one that isn't compiled.
        b[16..20].copy_from_slice(&(self.insns * 8).to_le_bytes());
        b[20..24].copy_from_slice(&(self.insns * 8).to_le_bytes()); // xlated_prog_len
        b[64..80].copy_from_slice(&self.name);
        b
    }
}

thread_local! {
    /// Programs attached to a target (a cgroup's path) at an attach type.
    static ATTACHED: RefCell<BTreeMap<(String, u32), Vec<Rc<Prog>>>> = const { RefCell::new(BTreeMap::new()) };
}

/// `BPF_PROG_ATTACH`: beside the others with `BPF_F_ALLOW_MULTI`, else
/// instead of what was there.
pub fn attach(target: &str, ty: u32, prog: Rc<Prog>, flags: u32) -> Result<(), i64> {
    const ALLOW_MULTI: u32 = 2;
    ATTACHED.with_borrow_mut(|a| {
        let v = a.entry((target.to_string(), ty)).or_default();
        if flags & ALLOW_MULTI == 0 {
            v.clear();
        } else if v.iter().any(|p| p.id == prog.id) {
            return Err(EINVAL);
        }
        v.push(prog);
        Ok(())
    })
}

/// `BPF_PROG_DETACH`: one program, or whatever is attached.
pub fn detach(target: &str, ty: u32, prog: Option<u32>) -> Result<(), i64> {
    ATTACHED.with_borrow_mut(|a| {
        let v = a.get_mut(&(target.to_string(), ty)).ok_or(ENOENT)?;
        let n = v.len();
        v.retain(|p| prog.is_some_and(|id| id != p.id));
        if v.len() == n { Err(ENOENT) } else { Ok(()) }
    })
}

/// `BPF_PROG_QUERY`: the ids of the programs attached.
pub fn attached(target: &str, ty: u32) -> Vec<u32> {
    ATTACHED.with_borrow(|a| a.get(&(target.to_string(), ty)).map_or(vec![], |v| v.iter().map(|p| p.id).collect()))
}

/// Type information a loader hands over (`BPF_BTF_LOAD`): kept, not used.
pub struct Btf {
    pub id: u32,
    pub data: Vec<u8>,
}

impl Btf {
    pub fn new(data: Vec<u8>) -> Result<Btf, i64> {
        // struct btf_header: magic, version, flags, hdr_len, ...
        if data.len() < 24 || data[..3] != [0x9f, 0xeb, 1] {
            return Err(EINVAL);
        }
        Ok(Btf { id: next_id(), data })
    }

    /// `struct bpf_btf_info`, its data pointer left 0.
    pub fn info(&self) -> Vec<u8> {
        let mut b = vec![0u8; 32];
        b[8..12].copy_from_slice(&(self.data.len() as u32).to_le_bytes());
        b[12..16].copy_from_slice(&self.id.to_le_bytes());
        b
    }
}

/// What a BPF file descriptor (or a pin in `/sys/fs/bpf`) holds.
#[derive(Clone)]
pub enum Obj {
    Map(Rc<RefCell<Map>>),
    Prog(Rc<Prog>),
    /// A link or raw tracepoint: attaches a program (to nothing, here).
    Link(Rc<Prog>),
    Btf(Rc<Btf>),
}

/// The kinds of object that `BPF_*_GET_NEXT_ID` list.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Prog,
    Map,
    Btf,
}

enum Known {
    Map(Weak<RefCell<Map>>),
    Prog(Weak<Prog>),
    Btf(Weak<Btf>),
}

impl Known {
    fn get(&self) -> Option<Obj> {
        match self {
            Known::Map(m) => m.upgrade().map(Obj::Map),
            Known::Prog(p) => p.upgrade().map(Obj::Prog),
            Known::Btf(b) => b.upgrade().map(Obj::Btf),
        }
    }
}

thread_local! {
    /// Every object made, by kind and id, while it is alive.
    static KNOWN: RefCell<BTreeMap<(Kind, u32), Known>> = const { RefCell::new(BTreeMap::new()) };
}

impl Obj {
    /// A new object, listed from now on.
    pub fn listed(self) -> Obj {
        let (key, known) = match &self {
            Obj::Map(m) => ((Kind::Map, m.borrow().id), Known::Map(Rc::downgrade(m))),
            Obj::Prog(p) => ((Kind::Prog, p.id), Known::Prog(Rc::downgrade(p))),
            Obj::Btf(b) => ((Kind::Btf, b.id), Known::Btf(Rc::downgrade(b))),
            Obj::Link(_) => return self,
        };
        KNOWN.with(|k| k.borrow_mut().insert(key, known));
        self
    }

    pub fn by_id(kind: Kind, id: u32) -> Result<Obj, i64> {
        KNOWN.with(|k| k.borrow().get(&(kind, id)).and_then(Known::get)).ok_or(ENOENT)
    }
}

/// The id after `id`: ENOENT past the last, which netbpfload insists on (it
/// stops the boot at any other error).
pub fn next_id_of(kind: Kind, id: u32) -> Result<u32, i64> {
    KNOWN.with(|k| {
        let mut k = k.borrow_mut();
        k.retain(|_, v| v.get().is_some());
        let next = k.range((std::ops::Bound::Excluded((kind, id)), std::ops::Bound::Included((kind, u32::MAX)))).next();
        next.map(|(&(_, id), _)| id).ok_or(ENOENT)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_maps_have_no_size() {
        assert!(Map::new(24, 4, 8, 0, 1, [0; 16]).is_ok() && Map::new(24, 4, 8, 5, 1, [0; 16]).is_err());
        assert!(Map::new(22, 0, 8, 5, 0, [0; 16]).is_ok() && Map::new(1, 0, 8, 5, 0, [0; 16]).is_err());
    }

    #[test]
    fn attach_replace_and_detach() {
        let p = || Rc::new(Prog::new(8, &[0; 8], [0; 16]));
        let (a, b) = (p(), p());
        attach("/t", 3, a.clone(), 0).unwrap();
        attach("/t", 3, b.clone(), 0).unwrap();
        assert_eq!(attached("/t", 3), [b.id]);
        attach("/t", 3, a.clone(), 2).unwrap();
        assert_eq!(attached("/t", 3), [b.id, a.id]);
        assert_eq!(attached("/t", 4), []);
        detach("/t", 3, Some(b.id)).unwrap();
        assert_eq!(attached("/t", 3), [a.id]);
        detach("/t", 3, None).unwrap();
        assert_eq!(detach("/t", 3, None), Err(ENOENT));
    }

    #[test]
    fn hash_map_semantics() {
        let mut m = Map::new(1, 4, 8, 2, 0, [0; 16]).unwrap();
        let (k1, k2, k3) = (1u32.to_le_bytes(), 2u32.to_le_bytes(), 3u32.to_le_bytes());
        assert_eq!(m.lookup(&k1), Err(ENOENT));
        assert_eq!(m.update(&k1, &[1; 8], BPF_EXIST), Err(ENOENT));
        m.update(&k1, &[1; 8], 0).unwrap();
        assert_eq!(m.update(&k1, &[2; 8], BPF_NOEXIST), Err(EEXIST));
        m.update(&k2, &[2; 8], BPF_NOEXIST).unwrap();
        assert_eq!(m.update(&k3, &[3; 8], 0), Err(E2BIG), "full");
        assert_eq!(m.lookup(&k2).unwrap(), [2; 8]);
        assert_eq!(m.next_key(None).unwrap(), k1);
        assert_eq!(m.next_key(Some(&k1)).unwrap(), k2);
        assert_eq!(m.next_key(Some(&k2)), Err(ENOENT));
        m.delete(&k1).unwrap();
        assert_eq!(m.next_key(Some(&k1)).unwrap(), k2, "a missing key restarts");
    }

    #[test]
    fn longest_prefix_wins() {
        // netd's local network rules: LPM tries with BPF_F_NO_PREALLOC.
        let mut m = Map::new(MAP_LPM_TRIE, 8, 1, 9, 1, [0; 16]).unwrap();
        let key = |bits: u32, a: [u8; 4]| [bits.to_le_bytes(), a].concat();
        m.update(&key(8, [10, 0, 0, 0]), &[1], 0).unwrap();
        m.update(&key(12, [10, 16, 0, 0]), &[2], 0).unwrap();
        assert_eq!(m.lookup(&key(32, [10, 1, 2, 3])).unwrap(), [1]);
        assert_eq!(m.lookup(&key(32, [10, 31, 2, 3])).unwrap(), [2]);
        assert_eq!(m.lookup(&key(32, [10, 32, 2, 3])).unwrap(), [1]);
        assert_eq!(m.lookup(&key(32, [11, 0, 0, 1])), Err(ENOENT));
        assert_eq!(m.lookup(&key(4, [10, 0, 0, 0])), Err(ENOENT));
        m.delete(&key(12, [10, 16, 0, 0])).unwrap();
        assert_eq!(m.lookup(&key(32, [10, 31, 2, 3])).unwrap(), [1]);
    }

    #[test]
    fn storage_and_mappable_maps() {
        // The two of netd.o that differ: sk_storage and configuration_map.
        assert!(Map::new(24, 4, 8, 0, 513, [0; 16]).is_ok());
        assert_eq!(Map::new(24, 4, 8, 1, 513, [0; 16]).err(), Some(EINVAL));
        assert_eq!(Map::new(1, 4, 8, 0, 0, [0; 16]).err(), Some(EINVAL));
        let mut m = Map::new(MAP_ARRAY, 4, 4, 2, BPF_F_MMAPABLE, [0; 16]).unwrap();
        let (one, pages) = (1u32.to_le_bytes(), m.mapped().unwrap());
        m.update(&one, &[7; 4], 0).unwrap();
        pages.borrow_mut().write_at(9, &[8]);
        assert_eq!(m.lookup(&one).unwrap(), [7, 8, 7, 7]);
        assert_eq!(pages.borrow().len(), PAGE);
        assert!(Map::new(MAP_ARRAY, 4, 4, 2, 0, [0; 16]).unwrap().mapped().is_none());
    }

    #[test]
    fn objects_are_listed_while_they_live() {
        assert_eq!(next_id_of(Kind::Map, 0), Err(ENOENT));
        let map = |n| Obj::Map(Rc::new(RefCell::new(Map::new(1, 4, 4, n, 0, [0; 16]).unwrap()))).listed();
        let (a, b) = (map(1), map(2));
        let p = Obj::Prog(Rc::new(Prog::new(1, &[0; 8], [0; 16]))).listed();
        let first = next_id_of(Kind::Map, 0).unwrap();
        let second = next_id_of(Kind::Map, first).unwrap();
        assert_eq!(next_id_of(Kind::Map, second), Err(ENOENT));
        assert!(matches!(Obj::by_id(Kind::Map, second), Ok(Obj::Map(m)) if m.borrow().max_entries == 2));
        assert!(Obj::by_id(Kind::Prog, second).is_err());
        drop(a);
        assert_eq!(next_id_of(Kind::Map, 0), Ok(second));
        assert!(next_id_of(Kind::Prog, 0).is_ok());
        drop((b, p));
        assert_eq!(next_id_of(Kind::Prog, 0), Err(ENOENT));
    }

    #[test]
    fn array_map_semantics() {
        let mut m = Map::new(MAP_ARRAY, 4, 4, 3, 0, [0; 16]).unwrap();
        assert_eq!(m.lookup(&1u32.to_le_bytes()).unwrap(), [0; 4], "slots exist, zeroed");
        assert_eq!(m.lookup(&3u32.to_le_bytes()), Err(ENOENT));
        m.update(&2u32.to_le_bytes(), &[7; 4], 0).unwrap();
        assert_eq!(m.lookup(&2u32.to_le_bytes()).unwrap(), [7; 4]);
        assert_eq!(m.delete(&2u32.to_le_bytes()), Err(EINVAL));
        assert_eq!(m.next_key(Some(&1u32.to_le_bytes())).unwrap(), 2u32.to_le_bytes());
        assert_eq!(m.next_key(Some(&2u32.to_le_bytes())), Err(ENOENT));
        let pc = Map::new(MAP_PERCPU_ARRAY, 4, 4, 1, 0, [0; 16]).unwrap();
        assert_eq!(pc.lookup(&0u32.to_le_bytes()).unwrap().len(), 8 * NR_CPUS);
        assert!(Map::new(MAP_RINGBUF, 0, 0, 4096, 0, [0; 16]).unwrap().ring.is_some());
        assert_eq!(Map::new(MAP_RINGBUF, 0, 0, 1000, 0, [0; 16]).err(), Some(EINVAL));
    }
}
