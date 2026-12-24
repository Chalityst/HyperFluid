//! A PCI bus with virtio devices, such as disks, for [`super`]'s computer.
//!
//! Devices are "modern" virtio: one memory window each, and interrupts as
//! messages (MSI-X), so no interrupt lines are needed. Every device has
//! a thread of its own, so processors go on while a disk reads.

use super::goldfish::{self, Space, AREA, AREA_SIZE};
use super::Ram;
use crate::inet::sys::Bell;
use crate::whp::Interrupter;
use std::collections::HashMap;
use std::fs::File;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::sync::atomic::{fence, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The devices' memory windows: one per slot.
pub const WINDOWS: u64 = 0xc000_0000;
pub const WINDOW: u64 = 0x8000;
/// Where in a window what is.
const ISR: u64 = 0x1000;
const DEVICE: u64 = 0x2000;
const NOTIFY: u64 = 0x3000;
const TABLE: u64 = 0x4000;
const PENDING: u64 = 0x5000;
/// Where MSI-X is in the configuration space.
const MSIX: usize = 0x90;
const QUEUE: u16 = 256;

const F_VERSION_1: u64 = 1 << 32;
const F_BLK_SEG_MAX: u64 = 1 << 2;
const F_BLK_RO: u64 = 1 << 5;
const F_BLK_FLUSH: u64 = 1 << 9;

#[derive(Clone, Copy, Default)]
struct Queue {
    size: u16,
    vector: u16,
    on: bool,
    desc: u64,
    avail: u64,
    used: u64,
}

const FRESH: Queue = Queue { size: QUEUE, vector: 0xffff, on: false, desc: 0, avail: 0, used: 0 };

struct State {
    config: [u8; 256],
    /// The last write to the window's address asked for its size.
    sizing: bool,
    features: u64,
    accepted: u64,
    select: [u32; 2],
    status: u8,
    config_vector: u16,
    queues: Vec<Queue>,
    queue_select: u16,
    isr: u8,
    table: Vec<u32>,
    /// Messages held back while the guest masked them, a bit for each.
    held: u64,
    /// The guest (or the host) told of something new.
    told: bool,
    /// Counts resets: requests from before are forgotten.
    age: u64,
    /// What the guest asks for (see [`Settings::Asked`]).
    asked: [u8; 2],
}

/// What a device tells of itself.
pub enum Settings {
    Fixed([u8; 64]),
    /// An input device's answers, by what the guest asks for (two bytes).
    Asked(HashMap<[u8; 2], Vec<u8>>),
}

/// A virtio device: its registers and queues. What it does is done by a
/// [`Worker`].
pub struct Virtio {
    slot: u8,
    own: Settings,
    state: Mutex<State>,
    bell: Condvar,
    /// Another one, for a worker that waits for more than this device.
    second: OnceLock<Bell>,
    ram: Ram,
    irq: Interrupter,
}

impl Virtio {
    /// A device of virtio's type `kind`, and of a PCI `class`.
    pub fn new(slot: u8, (kind, class): (u16, u8), features: u64, own: Settings, queues: usize, ram: Ram, irq: Interrupter) -> Arc<Virtio> {
        let mut c = [0u8; 256];
        let mut put = |at: usize, b: &[u8]| c[at..at + b.len()].copy_from_slice(b);
        put(0, &0x1af4u16.to_le_bytes());
        put(2, &(0x1040 + kind).to_le_bytes());
        put(6, &0x10u16.to_le_bytes()); // has capabilities
        put(8, &[1, 0, 0, class]); // revision 1
        put(0x10, &((WINDOWS + slot as u64 * WINDOW) as u32).to_le_bytes());
        put(0x2c, &0x1af4u16.to_le_bytes());
        put(0x2e, &0x1100u16.to_le_bytes());
        put(0x34, &[0x40]);
        // What is where in the window.
        let mut cap = |at: usize, next: usize, kind: u8, offset: u64, len: u32| {
            let n = if kind == 2 { 20 } else { 16 };
            put(at, &[9, next as u8, n, kind, 0, 0, 0, 0]);
            put(at + 8, &(offset as u32).to_le_bytes());
            put(at + 12, &len.to_le_bytes());
            if kind == 2 {
                put(at + 16, &4u32.to_le_bytes());
            }
        };
        cap(0x40, 0x50, 1, 0, 0x40);
        cap(0x50, 0x68, 2, NOTIFY, 0x1000);
        cap(0x68, 0x78, 3, ISR, 0x1000);
        cap(0x78, MSIX, 4, DEVICE, 0x1000);
        put(MSIX, &[0x11, 0, queues as u8, 0]); // a vector for each, and one for settings
        put(MSIX + 4, &(TABLE as u32).to_le_bytes());
        put(MSIX + 8, &(PENDING as u32).to_le_bytes());
        let state = State {
            config: c,
            sizing: false,
            features: features | F_VERSION_1,
            accepted: 0,
            select: [0; 2],
            status: 0,
            config_vector: 0xffff,
            queues: vec![FRESH; queues],
            queue_select: 0,
            isr: 0,
            table: [0, 0, 0, 1].repeat(queues + 1),
            held: 0,
            told: false,
            age: 0,
            asked: [0; 2],
        };
        Arc::new(Virtio { slot, own, state: Mutex::new(state), bell: Condvar::new(), second: OnceLock::new(), ram, irq })
    }

    /// The host has something for the device's worker.
    pub fn poke(&self) {
        self.state.lock().unwrap().told = true;
        self.ring();
    }

    fn ring(&self) {
        self.bell.notify_one();
        if let Some(b) = self.second.get() {
            b.ring();
        }
    }

    pub fn ring_too(&self, b: Bell) {
        let _ = self.second.set(b);
    }

    /// Send the messages that wait and may go. (Linux masks one while it
    /// moves it to another processor: what happens then must not be lost.)
    fn release(&self, s: &mut State) {
        if s.held == 0 || s.config[MSIX + 3] & 0xc0 != 0x80 {
            return;
        }
        for (i, e) in s.table.chunks_exact(4).enumerate() {
            if s.held >> i & 1 != 0 && e[3] & 1 == 0 {
                s.held &= !(1 << i);
                self.irq.message(e[0], e[2]);
            }
        }
    }

    fn config_read(&self, at: usize) -> u32 {
        let s = self.state.lock().unwrap();
        if at == 0x10 && s.sizing {
            return !(WINDOW as u32 - 1);
        }
        u32::from_le_bytes(s.config[at..at + 4].try_into().unwrap())
    }

    fn config_write(&self, at: usize, size: usize, v: u32) {
        let mut s = self.state.lock().unwrap();
        for i in 0..size {
            let b = (v >> (8 * i)) as u8;
            match at + i {
                4 | 5 | 0x3c => s.config[at + i] = b,
                k if k == MSIX + 3 => {
                    s.config[k] = b & 0xc0;
                    self.release(&mut s);
                }
                _ => {}
            }
        }
        if at == 0x10 && size == 4 {
            // (The window stays where it is: the kernel keeps what it finds.)
            s.sizing = v == u32::MAX;
        }
    }

    fn read(&self, at: u64, size: usize) -> u64 {
        let mut s = self.state.lock().unwrap();
        let mut regs = [0u8; 0x100];
        let mut put = |at: usize, b: &[u8]| regs[at..at + b.len()].copy_from_slice(b);
        match at & !0xfff {
            0 => {
                let q = s.queues.get(s.queue_select as usize).copied().unwrap_or_default();
                let f = if s.select[0] < 2 { (s.features >> (32 * s.select[0])) as u32 } else { 0 };
                put(0, &s.select[0].to_le_bytes());
                put(4, &f.to_le_bytes());
                put(8, &s.select[1].to_le_bytes());
                put(0x10, &s.config_vector.to_le_bytes());
                put(0x12, &(s.queues.len() as u16).to_le_bytes());
                put(0x14, &[s.status, 0]);
                put(0x16, &s.queue_select.to_le_bytes());
                put(0x18, &q.size.to_le_bytes());
                put(0x1a, &q.vector.to_le_bytes());
                put(0x1c, &(q.on as u16).to_le_bytes());
                put(0x20, &q.desc.to_le_bytes());
                put(0x28, &q.avail.to_le_bytes());
                put(0x30, &q.used.to_le_bytes());
            }
            ISR => put(0, &[std::mem::take(&mut s.isr)]),
            DEVICE => match &self.own {
                Settings::Fixed(b) => put(0, b),
                Settings::Asked(all) => {
                    let b = all.get(&s.asked).map_or(&[][..], |b| &b[..b.len().min(128)]);
                    put(0, &[s.asked[0], s.asked[1], b.len() as u8]);
                    put(8, b);
                }
            },
            TABLE => s.table.iter().enumerate().for_each(|(i, v)| put(i * 4, &v.to_le_bytes())),
            _ => {}
        };
        let k = (at & 0xfff) as usize;
        let mut v = [0u8; 8];
        if k + size <= regs.len() {
            v[..size].copy_from_slice(&regs[k..k + size]);
        }
        u64::from_le_bytes(v)
    }

    fn write(&self, at: u64, size: usize, v: u64) {
        let mut s = self.state.lock().unwrap();
        let s = &mut *s;
        let half = |old: u64, high: bool| match (size, high) {
            (8, _) => v,
            (_, false) => old & !0xffff_ffff | v & 0xffff_ffff,
            (_, true) => old & 0xffff_ffff | v << 32,
        };
        match at {
            0x00 => s.select[0] = v as u32,
            0x08 => s.select[1] = v as u32,
            0x0c if s.select[1] < 2 => {
                let n = 32 * s.select[1];
                s.accepted = s.accepted & !(0xffff_ffff << n) | (v & 0xffff_ffff) << n;
            }
            0x10 => s.config_vector = v as u16,
            0x14 => {
                s.status = v as u8;
                if v as u8 == 0 {
                    s.queues.fill(FRESH);
                    s.accepted = 0;
                    s.isr = 0;
                    s.held = 0;
                    s.age += 1;
                }
            }
            0x16 => s.queue_select = v as u16,
            0x18..0x38 => {
                let Some(q) = s.queues.get_mut(s.queue_select as usize) else { return };
                match at {
                    0x18 => q.size = (v as u16).min(QUEUE),
                    0x1a => q.vector = v as u16,
                    0x1c => q.on = v & 1 != 0,
                    0x20 | 0x24 => q.desc = half(q.desc, at == 0x24),
                    0x28 | 0x2c => q.avail = half(q.avail, at == 0x2c),
                    0x30 | 0x34 => q.used = half(q.used, at == 0x34),
                    _ => {}
                }
            }
            DEVICE..NOTIFY => {
                for i in 0..size.min(8) {
                    if let Some(b) = s.asked.get_mut((at - DEVICE) as usize + i) {
                        *b = (v >> (8 * i)) as u8;
                    }
                }
            }
            NOTIFY..TABLE => {
                s.told = true;
                self.ring();
            }
            TABLE.. => {
                if let Some(x) = s.table.get_mut((at - TABLE) as usize / 4) {
                    *x = v as u32;
                }
                self.release(s);
            }
            _ => {}
        }
    }
}

/// A request: where it is, and its buffers (address, length, for the
/// device to write).
pub struct Request {
    head: u16,
    pub parts: Vec<(u64, usize, bool)>,
}

/// A device's side of its queues.
pub struct Worker {
    pub dev: Arc<Virtio>,
    queues: Vec<Queue>,
    next: Vec<u16>,
    age: u64,
}

impl Worker {
    pub fn new(dev: Arc<Virtio>) -> Worker {
        Worker { dev, queues: Vec::new(), next: Vec::new(), age: u64::MAX }
    }

    /// Wait until there is something new (at most so long): false if the
    /// guest started the device afresh.
    pub fn wait(&mut self, most: Option<Duration>) -> bool {
        let mut s = self.dev.state.lock().unwrap();
        let until = most.map(|t| Instant::now() + t);
        while !s.told {
            s = match until.map(|u| u.saturating_duration_since(Instant::now())) {
                None => self.dev.bell.wait(s).unwrap(),
                Some(t) if t.is_zero() => break,
                Some(t) => self.dev.bell.wait_timeout(s, t).unwrap().0,
            };
        }
        s.told = false;
        self.queues.clone_from(&s.queues);
        let same = self.age == s.age;
        if !same {
            self.age = s.age;
            self.next = vec![0; s.queues.len()];
        }
        same
    }

    /// Has the guest's driver set queue `i` up?
    pub fn ready(&self, i: usize) -> bool {
        self.queues.get(i).is_some_and(|q| q.on)
    }

    /// Queue `i`, for a trace: how far each side is, and its message.
    pub fn about(&self, i: usize) -> String {
        let (q, ram, s) = (&self.queues[i], &self.dev.ram, self.dev.state.lock().unwrap());
        let e = s.table.chunks_exact(4).nth(q.vector as usize);
        format!("given {}, taken {}, flags {}, vector {} {e:x?}, held {}", ram.get::<u16>(q.avail + 2), self.next[i], ram.get::<u16>(q.avail), q.vector, s.held)
    }

    /// The next request of queue `i`.
    pub fn take(&mut self, i: usize) -> Option<Request> {
        let (q, ram) = (self.queues.get(i).filter(|q| q.on && q.size > 0)?, &self.dev.ram);
        if ram.get::<u16>(q.avail + 2) == self.next[i] {
            return None;
        }
        fence(SeqCst);
        let head = ram.get::<u16>(q.avail + 4 + (self.next[i] % q.size) as u64 * 2);
        self.next[i] = self.next[i].wrapping_add(1);
        let mut parts = Vec::with_capacity(8);
        let mut at = head;
        loop {
            let d = q.desc + (at % q.size) as u64 * 16;
            let (addr, len, flags): (u64, u32, u16) = (ram.get(d), ram.get(d + 8), ram.get(d + 12));
            parts.push((addr, len as usize, flags & 2 != 0));
            if flags & 1 == 0 || parts.len() > q.size as usize {
                break;
            }
            at = ram.get(d + 14);
        }
        Some(Request { head, parts })
    }

    /// A request is done, with `n` bytes written to it.
    pub fn done(&self, i: usize, r: &Request, n: u32) {
        let (q, ram) = (&self.queues[i], &self.dev.ram);
        let used = ram.get::<u16>(q.used + 2);
        let e = q.used + 4 + (used % q.size) as u64 * 8;
        ram.put(e, r.head as u32);
        ram.put(e + 4, n);
        fence(SeqCst);
        ram.put(q.used + 2, used.wrapping_add(1));
        fence(SeqCst);
    }

    /// Several requests are done, which belong together.
    pub fn done_all(&self, i: usize, all: &[(Request, u32)]) {
        let (q, ram) = (&self.queues[i], &self.dev.ram);
        let used = ram.get::<u16>(q.used + 2);
        for (k, (r, n)) in all.iter().enumerate() {
            let e = q.used + 4 + (used.wrapping_add(k as u16) % q.size) as u64 * 8;
            ram.put(e, r.head as u32);
            ram.put(e + 4, *n);
        }
        fence(SeqCst);
        ram.put(q.used + 2, used.wrapping_add(all.len() as u16));
        fence(SeqCst);
    }

    /// How many requests of queue `i` can be taken.
    pub fn spare(&self, i: usize) -> usize {
        self.queues.get(i).filter(|q| q.on && q.size > 0).map_or(0, |q| self.dev.ram.get::<u16>(q.avail + 2).wrapping_sub(self.next[i]) as usize)
    }

    /// The features the guest's driver chose.
    pub fn accepted(&self) -> u64 {
        self.dev.state.lock().unwrap().accepted
    }

    /// Tell the guest of what is done in queue `i`, if it wants to know.
    pub fn tell(&self, i: usize) {
        let mut s = self.dev.state.lock().unwrap();
        let q = &self.queues[i];
        if s.age == self.age && self.dev.ram.get::<u16>(q.avail) & 1 == 0 {
            s.isr |= 1;
            if (q.vector as usize) < s.table.len() / 4 {
                s.held |= 1 << q.vector;
                self.dev.release(&mut s);
            }
        }
    }
}

/// What a disk holds.
pub enum Store {
    File(File),
    /// Read-only, put together from pieces: (place, length, contents), in
    /// order, some of them parts of a file. Zeros in between.
    Pieces(File, Vec<(u64, u64, Piece)>),
}

pub enum Piece {
    Memory(Vec<u8>),
    /// From this place in the file.
    File(u64),
}

impl Store {
    pub fn read(&self, b: &mut [u8], at: u64) -> std::io::Result<usize> {
        match self {
            Store::File(f) => f.seek_read(b, at),
            Store::Pieces(f, pieces) => {
                let k = pieces.partition_point(|p| p.0 <= at);
                let next = pieces.get(k).map_or(u64::MAX, |p| p.0);
                let Some((start, len, piece)) = k.checked_sub(1).map(|k| &pieces[k]) else { return Ok(0) };
                let into = at - start;
                if into >= *len {
                    // Between two pieces.
                    let n = b.len().min((next - at) as usize);
                    b[..n].fill(0);
                    return Ok(n);
                }
                let n = b.len().min((len - into) as usize);
                match piece {
                    Piece::Memory(m) => b[..n].copy_from_slice(&m[into as usize..][..n]),
                    Piece::File(from) => return f.seek_read(&mut b[..n], from + into),
                }
                Ok(n)
            }
        }
    }

    fn write(&self, b: &[u8], at: u64) -> std::io::Result<usize> {
        match self {
            Store::File(f) => f.seek_write(b, at),
            Store::Pieces(..) => Ok(0),
        }
    }
}

/// A disk.
struct Disk {
    store: Store,
    sectors: u64,
    readonly: bool,
    slot: u8,
    ram: Ram,
}

/// Start a disk, with a thread of its own (it ends with this program:
/// the guest's memory is given back only then).
pub fn disk(slot: u8, path: &str, readonly: bool, ram: Ram, irq: Interrupter) -> Result<Arc<Virtio>, String> {
    // (FILE_SHARE_READ: two phones writing to one disk would ruin it.)
    let file = File::options().read(true).write(!readonly).share_mode(if readonly { 7 } else { 1 }).open(path).map_err(|e| format!("{path}: {e}"))?;
    let sectors = file.metadata().map_err(|e| e.to_string())?.len() / 512;
    Ok(start(slot, Store::File(file), sectors, readonly, ram, irq))
}

/// A read-only disk with this on it.
pub fn disk_of(slot: u8, store: Store, size: u64, ram: Ram, irq: Interrupter) -> Arc<Virtio> {
    start(slot, store, size / 512, true, ram, irq)
}

fn start(slot: u8, store: Store, sectors: u64, readonly: bool, ram: Ram, irq: Interrupter) -> Arc<Virtio> {
    let mut c = [0u8; 64];
    c[..8].copy_from_slice(&sectors.to_le_bytes());
    c[12..16].copy_from_slice(&(QUEUE as u32 - 2).to_le_bytes());
    c[20..24].copy_from_slice(&512u32.to_le_bytes());
    let features = F_BLK_SEG_MAX | F_BLK_FLUSH | if readonly { F_BLK_RO } else { 0 };
    let dev = Virtio::new(slot, (2, 1), features, Settings::Fixed(c), 1, ram, irq);
    let (d, mut w) = (Disk { store, sectors, readonly, slot, ram }, Worker::new(dev.clone()));
    std::thread::spawn(move || loop {
        w.wait(None);
        let mut any = false;
        while let Some(r) = w.take(0) {
            w.done(0, &r, d.request(&r.parts));
            any = true;
        }
        if any {
            w.tell(0);
        }
    });
    dev
}

impl Disk {
    /// One request: bytes written to the guest.
    fn request(&self, parts: &[(u64, usize, bool)]) -> u32 {
        let Some((&(first, _, _), &(last, last_len, _))) = parts.first().zip(parts.last()).filter(|_| parts.len() > 1) else { return 0 };
        let (kind, sector): (u32, u64) = (self.ram.get(first), self.ram.get(first + 8));
        let mut offset = sector * 512;
        let mut wrote = 1;
        let mut ok = 0u8;
        let mut parts = &parts[1..parts.len() - 1];
        if kind == 1 {
            // Many zeros (Android readies unused tables so) need no room.
            let all: u64 = parts.iter().map(|p| p.1 as u64).sum();
            let zeros = |p: &(u64, usize, bool)| self.ram.bytes(p.0, p.1).is_some_and(|b| b.iter().all(|v| *v == 0));
            if let Store::File(f) = &self.store {
                if all >= 1 << 16 && !self.readonly && offset + all <= self.sectors * 512 && parts.iter().all(zeros) && super::phone::zero(f, offset, all).is_ok() {
                    parts = &[];
                }
            }
        }
        for &(addr, len, to_guest) in parts {
            let Some(b) = self.ram.bytes(addr, len) else {
                ok = 1;
                break;
            };
            match (kind, to_guest) {
                (0, true) => {
                    let mut k = 0;
                    while k < len {
                        match self.store.read(&mut b[k..], offset + k as u64) {
                            Ok(0) => {
                                b[k..].fill(0);
                                k = len;
                            }
                            Ok(n) => k += n,
                            Err(_) => {
                                ok = 1;
                                break;
                            }
                        }
                    }
                    wrote += len as u32;
                }
                (1, false) if !self.readonly && offset + len as u64 <= self.sectors * 512 => {
                    let mut k = 0;
                    while k < len {
                        match self.store.write(&b[k..], offset + k as u64) {
                            Ok(n) if n > 0 => k += n,
                            _ => {
                                ok = 1;
                                break;
                            }
                        }
                    }
                }
                (8, true) => {
                    let id = format!("hyperfluid-{}", self.slot);
                    b.fill(0);
                    let n = id.len().min(len);
                    b[..n].copy_from_slice(&id.as_bytes()[..n]);
                    wrote += len as u32;
                }
                _ => ok = 2,
            }
            offset += len as u64;
        }
        if !matches!(kind, 0 | 1 | 4 | 8) {
            ok = 2;
        }
        // (A flush leaves the data with Windows, which writes it in time.)
        self.ram.put(last + last_len as u64 - 1, ok);
        wrote
    }
}

/// The bus: configuration through ports 0xcf8 and 0xcfc.
pub struct Bus {
    devices: Vec<Arc<Virtio>>,
    space: Space,
    address: Mutex<u32>,
}

impl Bus {
    pub fn new(devices: Vec<Arc<Virtio>>, space: Space) -> Bus {
        Bus { devices, space, address: Mutex::new(0) }
    }

    fn target(&self) -> Option<(u8, usize)> {
        let a = *self.address.lock().unwrap();
        // (Bus 0, function 0.)
        (a >> 31 == 1 && a >> 8 & 0xff_ff & !0xf8 == 0).then_some(((a >> 11 & 31) as u8, (a & 0xfc) as usize))
    }

    pub fn port_read(&self, port: u16, size: usize) -> u32 {
        if port < 0xcfc {
            return *self.address.lock().unwrap();
        }
        let _ = size;
        let v = match self.target() {
            // The bridge to the processors.
            Some((0, at)) => match at {
                0 => 0x1237_8086,
                8 => 0x0600_0002,
                _ => 0,
            },
            Some((goldfish::SLOT, at)) => self.space.config_read(at),
            Some((slot, at)) => self.devices.iter().find(|d| d.slot == slot).map_or(u32::MAX, |d| d.config_read(at)),
            None => u32::MAX,
        };
        v >> (8 * (port & 3))
    }

    pub fn port_write(&self, port: u16, size: usize, v: u32) {
        if port == 0xcf8 && size == 4 {
            *self.address.lock().unwrap() = v;
        } else if let (0xcfc.., Some((slot, at))) = (port, self.target()) {
            if slot == goldfish::SLOT {
                self.space.config_write(at + (port & 3) as usize, size, v);
            } else if let Some(d) = self.devices.iter().find(|d| d.slot == slot) {
                d.config_write(at + (port & 3) as usize, size, v);
            }
        }
    }

    fn at(&self, gpa: u64) -> Option<(&Virtio, u64)> {
        let o = gpa.checked_sub(WINDOWS)?;
        self.devices.iter().find(|d| d.slot as u64 == o / WINDOW).map(|d| (&**d, o % WINDOW))
    }

    pub fn read(&self, gpa: u64, size: usize) -> Option<u64> {
        if let Some(at) = goldfish::Space::at(gpa) {
            return Some(self.space.read(at) as u64);
        }
        self.at(gpa).map(|(d, at)| d.read(at, size))
    }

    pub fn write(&self, gpa: u64, size: usize, v: u64) -> bool {
        if let Some(at) = goldfish::Space::at(gpa) {
            self.space.write(at, v as u32);
            return true;
        }
        self.at(gpa).map(|(d, at)| d.write(at, size, v)).is_some()
    }
}

/// The bus for ACPI: a host bridge, and what addresses are its; and the
/// devices that are not on it.
pub fn acpi() -> Vec<u8> {
    let mut crs = vec![0x88, 0x0d, 0, 2, 0x0c, 0]; // bus numbers
    for v in [0u16, 0, 0xff, 0, 0x100] {
        crs.extend(v.to_le_bytes());
    }
    crs.extend([0x47, 1, 0xf8, 0x0c, 0xf8, 0x0c, 1, 8]); // its ports
    crs.extend([0x87, 0x17, 0, 0, 0x0c, 1]); // memory
    for v in [0u32, WINDOWS as u32, 0xdfff_ffff, 0, 0x2000_0000] {
        crs.extend(v.to_le_bytes());
    }
    crs.extend([0x8a, 0x2b, 0, 0, 0x0c, 3]); // memory above 4 GB
    for v in [0u64, AREA, AREA + AREA_SIZE - 1, 0, AREA_SIZE] {
        crs.extend(v.to_le_bytes());
    }
    crs.extend([0x79, 0]);
    // (Lengths count themselves; two bytes hold up to 4095.)
    let long = |b: Vec<u8>| {
        let n = b.len() + 2;
        [vec![0x40 | (n & 15) as u8, (n >> 4) as u8], b].concat()
    };
    let device = |name: &[u8], id: &[u8], crs: Vec<u8>| {
        let buffer = [vec![0x11], long([vec![0x0a, crs.len() as u8], crs].concat())].concat();
        let d = [name, &[0x08], b"_HID", id, &[0x08], b"_CRS", &buffer].concat();
        [vec![0x5b, 0x82], long(d)].concat()
    };
    let mut all = device(b"PCI0", &[0x0c, 0x41, 0xd0, 0x0a, 0x03], crs);
    for (name, id, at, pin) in [(b"GFPI", b"\x0dGFSH0003\0", goldfish::PIPE, goldfish::PIPE_PIN), (b"GFSY", b"\x0dGFSH0006\0", goldfish::SYNC, goldfish::SYNC_PIN)] {
        let mut crs = vec![0x86, 9, 0, 1];
        crs.extend((at as u32).to_le_bytes());
        crs.extend(0x1000u32.to_le_bytes());
        crs.extend([0x89, 6, 0, 3, 1]); // an interrupt, sent on each rise
        crs.extend(pin.to_le_bytes());
        crs.extend([0x79, 0]);
        all.extend(device(name, id, crs));
    }
    [vec![0x10], long([&b"\\_SB_"[..], &all].concat())].concat()
}
