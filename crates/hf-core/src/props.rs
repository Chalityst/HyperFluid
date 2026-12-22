//! Android system properties, served the way `init` serves them.
//!
//! Properties live in a shared memory area that every process maps
//! read-only from `/dev/__properties__` and reads directly (no IPC). The
//! area uses bionic's own format (`prop_area`): a header, then a trie with
//! one binary tree per dotted name component, then `prop_info` records.
//! This is bionic's "pre-split" layout: one area holds every property.
//!
//! Changes go through the property service socket,
//! `/dev/socket/property_service` (protocol `PROP_MSG_SETPROP2`). HyperFluid
//! answers it itself, the way `init` does: [`Service::serve`] runs between
//! syscalls, accepts connections, applies requests to the area (in place,
//! bumping serial numbers) and replies.
//!
//! At start the area is filled from the image's `build.prop` files, in
//! `init`'s order (later partitions override earlier ones), plus the values
//! the emulator itself sets.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;

use crate::ipc::{Listener, Registry, Sock, SOCK_STREAM};
use crate::memory::{Shm, ShmRef};

pub const AREA_PATH: &str = "/dev/__properties__";
pub const SOCKET_PATH: &str = "/dev/socket/property_service";

/// Bionic's `PA_SIZE`.
const AREA_SIZE: usize = 128 * 1024;
/// `sizeof(prop_area)`: the header before the trie.
const HEADER: usize = 128;
const MAGIC: u32 = 0x504f_5250; // "PROP"
const VERSION: u32 = 0xfc6e_d0ab;
/// `PROP_VALUE_MAX`.
pub const VALUE_MAX: usize = 92;
/// `sizeof(prop_bt)` (without its name).
const BT: usize = 20;
/// `sizeof(prop_info)` (without its name).
const INFO: usize = 4 + VALUE_MAX;
const LONG_FLAG: u32 = 1 << 16;
const LONG_ERROR: &str = "Must use __system_property_read_callback() to read";

const SETPROP2: u32 = 0x0002_0001;
const PROP_SUCCESS: u32 = 0;
const PROP_ERROR_READ_ONLY: u32 = 0x0b;
const PROP_ERROR_INVALID_NAME: u32 = 0x10;
const PROP_ERROR_INVALID_VALUE: u32 = 0x14;

/// The property area: a mirror of the shared bytes plus the trie logic.
struct Area {
    shm: ShmRef,
    bytes: Vec<u8>,
}

impl Area {
    fn new() -> Area {
        let mut a = Area { shm: Shm::new(AREA_SIZE, ""), bytes: vec![0; AREA_SIZE] };
        // The root node, then the "dirty backup area" bionic reserves.
        a.put32(0, (BT + VALUE_MAX) as u32);
        a.put32(8, MAGIC);
        a.put32(12, VERSION);
        a
    }

    fn get32(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.bytes[at..at + 4].try_into().unwrap())
    }

    fn put(&mut self, at: usize, b: &[u8]) {
        self.bytes[at..at + b.len()].copy_from_slice(b);
        self.shm.borrow_mut().write_at(at, b);
    }

    fn put32(&mut self, at: usize, v: u32) {
        self.put(at, &v.to_le_bytes());
    }

    /// Allocate in the data area; returns the offset from the data start.
    fn alloc(&mut self, size: usize) -> Option<u32> {
        let used = self.get32(0) as usize;
        let size = size.next_multiple_of(4);
        if HEADER + used + size > AREA_SIZE {
            return None;
        }
        self.put32(0, (used + size) as u32);
        Some(used as u32)
    }

    /// Absolute offset of data offset `off`.
    fn at(off: u32) -> usize {
        HEADER + off as usize
    }

    fn new_bt(&mut self, name: &[u8]) -> Option<u32> {
        let off = self.alloc(BT + name.len() + 1)?;
        let a = Self::at(off);
        self.put32(a, name.len() as u32);
        self.put(a + BT, name);
        Some(off)
    }

    fn bt_name(&self, off: u32) -> &[u8] {
        let a = Self::at(off);
        let n = self.get32(a) as usize;
        &self.bytes[a + BT..a + BT + n]
    }

    /// Find (or add) `name` in the binary tree rooted at `root`.
    fn find_in_tree(&mut self, root: u32, name: &[u8], add: bool) -> Option<u32> {
        let mut cur = root;
        loop {
            let other = self.bt_name(cur);
            let ord = name.len().cmp(&other.len()).then_with(|| name.cmp(other));
            let link = match ord {
                std::cmp::Ordering::Equal => return Some(cur),
                std::cmp::Ordering::Less => Self::at(cur) + 8,     // left
                std::cmp::Ordering::Greater => Self::at(cur) + 12, // right
            };
            match self.get32(link) {
                0 if add => {
                    let n = self.new_bt(name)?;
                    self.put32(link, n);
                    return Some(n);
                }
                0 => return None,
                next => cur = next,
            }
        }
    }

    /// The trie node for a full property name.
    fn find_node(&mut self, name: &str, add: bool) -> Option<u32> {
        let mut cur = 0u32; // the root node
        for part in name.split('.') {
            if part.is_empty() {
                return None;
            }
            let children = Self::at(cur) + 16;
            let root = match self.get32(children) {
                0 if add => {
                    let n = self.new_bt(part.as_bytes())?;
                    self.put32(children, n);
                    n
                }
                0 => return None,
                r => r,
            };
            cur = self.find_in_tree(root, part.as_bytes(), add)?;
        }
        Some(cur)
    }

    /// The `prop_info` of `name`, if set.
    fn info(&mut self, name: &str) -> Option<usize> {
        let node = self.find_node(name, false)?;
        match self.get32(Self::at(node) + 4) {
            0 => None,
            p => Some(Self::at(p)),
        }
    }

    fn add(&mut self, name: &str, value: &str) -> Option<()> {
        let node = self.find_node(name, true)?;
        let off = self.alloc(INFO + name.len() + 1)?;
        let a = Self::at(off);
        self.put(a + INFO, name.as_bytes());
        if value.len() >= VALUE_MAX {
            let long = self.alloc(value.len() + 1)?;
            self.put(Self::at(long), value.as_bytes());
            self.put(a + 4, LONG_ERROR.as_bytes());
            self.put32(a + 4 + 56, long - off); // relative to the prop_info
            self.put32(a, ((LONG_ERROR.len() as u32) << 24) | LONG_FLAG);
        } else {
            self.put(a + 4, value.as_bytes());
            self.put32(a, (value.len() as u32) << 24);
        }
        self.put32(Self::at(node) + 4, off);
        Some(())
    }

    /// Change a short value in place, as bionic's `Update` does.
    fn update(&mut self, info: usize, value: &str) {
        let mut v = [0u8; VALUE_MAX];
        v[..value.len()].copy_from_slice(value.as_bytes());
        self.put(info + 4, &v);
        let serial = self.get32(info);
        self.put32(info, ((value.len() as u32) << 24) | ((serial + 2) & 0xff_fffe));
    }

    fn value(&self, info: usize) -> String {
        let serial = self.get32(info);
        let b = if serial & LONG_FLAG != 0 {
            let at = info + self.get32(info + 4 + 56) as usize;
            let end = self.bytes[at..].iter().position(|&c| c == 0).unwrap_or(0);
            &self.bytes[at..at + end]
        } else {
            &self.bytes[info + 4..info + 4 + (serial >> 24) as usize]
        };
        String::from_utf8_lossy(b).into_owned()
    }
}

/// A connection to the property service, with its unparsed input.
struct Conn {
    sock: Sock,
    buf: Vec<u8>,
}

pub struct Service {
    area: Area,
    listener: Rc<RefCell<Listener>>,
    conns: Vec<Conn>,
}

pub type ServiceRef = Rc<RefCell<Service>>;

/// Property files `init` loads, in order.
const PROP_FILES: &[&str] = &[
    "/system/etc/prop.default",
    "/system/build.prop",
    "/system_ext/etc/build.prop",
    "/vendor/default.prop",
    "/vendor/build.prop",
    "/vendor_dlkm/etc/build.prop",
    "/odm/etc/build.prop",
    "/product/etc/build.prop",
];

/// What the emulator (as kernel command line and `init`) sets.
const DEFAULTS: &[(&str, &str)] = &[
    ("ro.property_service.version", "2"),
    ("ro.hardware", "ranchu"),
    ("ro.boot.hardware", "ranchu"),
    ("ro.boot.qemu", "1"),
    ("ro.kernel.qemu", "1"),
    ("ro.serialno", "HYPERFLUID0001"),
    ("ro.boot.serialno", "HYPERFLUID0001"),
    ("ro.baseband", "unknown"),
    ("ro.bootmode", "unknown"),
    ("ro.boottime.init", "0"),
    ("init.svc.hyperfluid", "running"),
];

/// Parse `build.prop` lines into `props` (`key?=value` only if unset).
pub fn parse_props(text: &str, props: &mut BTreeMap<String, String>) {
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') || line.starts_with("import ") {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let (k, v) = (k.trim(), v.trim());
        if let Some(k) = k.strip_suffix('?') {
            props.entry(k.trim().to_string()).or_insert_with(|| v.to_string());
        } else {
            props.insert(k.to_string(), v.to_string());
        }
    }
}

/// What `init` derives after loading the files: `ro.product.*` from the
/// per-partition values, the CPU ABI lists, and the build fingerprint.
pub fn derive(props: &mut BTreeMap<String, String>) {
    let order: Vec<String> = props
        .get("ro.product.property_source_order")
        .map_or("product,odm,vendor,system_ext,system", |s| s.as_str())
        .split(',')
        .map(str::to_string)
        .collect();
    for field in ["brand", "device", "manufacturer", "model", "name"] {
        let key = format!("ro.product.{field}");
        if props.contains_key(&key) {
            continue;
        }
        if let Some(v) = order.iter().find_map(|p| props.get(&format!("ro.product.{p}.{field}")).filter(|v| !v.is_empty())) {
            props.insert(key, v.clone());
        }
    }
    for suffix in ["", "32", "64"] {
        let key = format!("ro.product.cpu.abilist{suffix}");
        if !props.contains_key(&key) {
            let v = ["odm", "vendor", "product", "system"].iter().find_map(|p| props.get(&format!("ro.{p}.product.cpu.abilist{suffix}")));
            if let Some(v) = v.cloned() {
                props.insert(key, v);
            }
        }
    }
    if !props.contains_key("ro.build.fingerprint") {
        let g = |k: &str| props.get(k).cloned().unwrap_or_default();
        let fp = format!(
            "{}/{}/{}:{}/{}/{}:{}/{}",
            g("ro.product.brand"),
            g("ro.product.name"),
            g("ro.product.device"),
            g("ro.build.version.release_or_codename"),
            g("ro.build.id"),
            g("ro.build.version.incremental"),
            g("ro.build.type"),
            g("ro.build.tags")
        );
        props.insert("ro.build.fingerprint".into(), fp);
    }
}

impl Service {
    /// Load the properties of the guest root and start listening.
    pub fn start(read: impl Fn(&str) -> Option<String>, reg: &Registry) -> ServiceRef {
        let mut props = BTreeMap::new();
        for (k, v) in DEFAULTS {
            props.insert(k.to_string(), v.to_string());
        }
        for f in PROP_FILES {
            if let Some(text) = read(f) {
                parse_props(&text, &mut props);
            }
        }
        derive(&mut props);
        let mut area = Area::new();
        for (k, v) in &props {
            if area.add(k, v).is_none() {
                break; // area full
            }
        }
        let listener = Listener::new(SOCK_STREAM, SOCKET_PATH);
        reg.borrow_mut().insert(SOCKET_PATH.into(), Rc::downgrade(&listener));
        Rc::new(RefCell::new(Service { area, listener, conns: Vec::new() }))
    }

    /// Build one from a host root directory (tests, tools).
    pub fn from_root(root: &Path, reg: &Registry) -> ServiceRef {
        Self::start(|p| std::fs::read_to_string(root.join(p.trim_start_matches('/'))).ok(), reg)
    }

    /// The shared memory processes map at `/dev/__properties__`.
    pub fn area(&self) -> ShmRef {
        self.area.shm.clone()
    }

    pub fn get(&mut self, name: &str) -> Option<String> {
        let i = self.area.info(name)?;
        Some(self.area.value(i))
    }

    /// `__system_property_set` as `init` handles it.
    pub fn set(&mut self, name: &str, value: &str) -> u32 {
        let valid = !name.is_empty() && name.split('.').all(|p| !p.is_empty()) && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"_-.@:".contains(&c));
        if !valid {
            return PROP_ERROR_INVALID_NAME;
        }
        let ro = name.starts_with("ro.");
        if value.len() >= VALUE_MAX && !ro {
            return PROP_ERROR_INVALID_VALUE;
        }
        match self.area.info(name) {
            Some(_) if ro => return PROP_ERROR_READ_ONLY,
            Some(i) => self.area.update(i, value),
            None => {
                if self.area.add(name, value).is_none() {
                    return PROP_ERROR_INVALID_VALUE;
                }
            }
        }
        // The area's serial: what `__system_property_wait_any` watches.
        let s = self.area.get32(4);
        self.area.put32(4, s.wrapping_add(1));
        PROP_SUCCESS
    }

    /// Accept and answer requests. Returns true if a property changed.
    pub fn serve(&mut self) -> bool {
        let listening = Sock::Listening(self.listener.clone());
        while let Ok(s) = listening.accept(true) {
            self.conns.push(Conn { sock: s, buf: Vec::new() });
        }
        let mut changed = false;
        let mut i = 0;
        while i < self.conns.len() {
            let mut chunk = [0u8; 4096];
            let mut closed = false;
            loop {
                match self.conns[i].sock.read(&mut chunk, true) {
                    Ok(0) => {
                        closed = true;
                        break;
                    }
                    Ok(n) => self.conns[i].buf.extend_from_slice(&chunk[..n]),
                    Err(_) => break,
                }
            }
            while let Some((req, used)) = parse(&self.conns[i].buf) {
                self.conns[i].buf.drain(..used);
                let reply = match req {
                    Some((name, value)) => {
                        let r = self.set(&name, &value);
                        changed |= r == PROP_SUCCESS;
                        r
                    }
                    None => PROP_ERROR_INVALID_NAME,
                };
                let _ = self.conns[i].sock.write(&reply.to_le_bytes(), true);
            }
            if closed {
                self.conns.remove(i);
            } else {
                i += 1;
            }
        }
        changed
    }
}

/// One `PROP_MSG_SETPROP2` request: Some((name, value)) or None for an
/// unknown command; with the bytes it used. None while incomplete.
#[allow(clippy::type_complexity)]
fn parse(b: &[u8]) -> Option<(Option<(String, String)>, usize)> {
    let u32_at = |i: usize| b.get(i..i + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap()) as usize);
    let cmd = u32_at(0)? as u32;
    if cmd != SETPROP2 {
        return Some((None, b.len()));
    }
    let nlen = u32_at(4)?;
    let name = b.get(8..8 + nlen)?;
    let vlen = u32_at(8 + nlen)?;
    let value = b.get(12 + nlen..12 + nlen + vlen)?;
    let s = |v: &[u8]| String::from_utf8_lossy(v).into_owned();
    Some((Some((s(name), s(value))), 12 + nlen + vlen))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn area_trie_and_updates() {
        let reg: Registry = Rc::new(RefCell::new(HashMap::new()));
        let text = "# comment\nro.build.version.sdk=34\nro.product.model=HyperFluid\nimport /x\nro.product.model?=ignored\npersist.x?=1\n";
        let svc = Service::start(|p| (p == "/system/build.prop").then(|| text.to_string()), &reg);
        let mut s = svc.borrow_mut();
        assert_eq!(s.get("ro.build.version.sdk").as_deref(), Some("34"));
        assert_eq!(s.get("ro.product.model").as_deref(), Some("HyperFluid"));
        assert_eq!(s.get("persist.x").as_deref(), Some("1"));
        assert_eq!(s.get("ro.build.version"), None, "an inner node is not a property");
        assert_eq!(s.set("ro.build.version.sdk", "35"), PROP_ERROR_READ_ONLY);
        assert_eq!(s.set("debug.hf", "1"), PROP_SUCCESS);
        assert_eq!(s.set("debug.hf", "22"), PROP_SUCCESS);
        assert_eq!(s.get("debug.hf").as_deref(), Some("22"));
        let long = "x".repeat(200);
        assert_eq!(s.set("ro.long", &long), PROP_SUCCESS);
        assert_eq!(s.get("ro.long"), Some(long));
        assert_eq!(s.set("bad..name", "1"), PROP_ERROR_INVALID_NAME);
        // The shared area matches the mirror, with bionic's header.
        let mut hdr = [0u8; 16];
        s.area().borrow().read_at(0, &mut hdr);
        assert_eq!(u32::from_le_bytes(hdr[8..12].try_into().unwrap()), MAGIC);
        assert_eq!(u32::from_le_bytes(hdr[4..8].try_into().unwrap()), 3, "three successful sets");
        drop(s);

        // Over the socket, as setprop does.
        let mut c = Sock::Fresh { stype: SOCK_STREAM, name: None };
        c.connect(&reg, SOCKET_PATH, [9, 0, 0]).unwrap();
        let mut msg = SETPROP2.to_le_bytes().to_vec();
        for f in ["sys.hf.ready", "1"] {
            msg.extend((f.len() as u32).to_le_bytes());
            msg.extend(f.as_bytes());
        }
        c.write(&msg, true).unwrap();
        assert!(svc.borrow_mut().serve());
        let mut r = [0u8; 4];
        assert_eq!(c.read(&mut r, true), Ok(4));
        assert_eq!(u32::from_le_bytes(r), PROP_SUCCESS);
        assert_eq!(svc.borrow_mut().get("sys.hf.ready").as_deref(), Some("1"));
    }
}
