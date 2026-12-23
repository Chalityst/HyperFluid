//! A PCI bus with virtio disks for [`super`]'s computer.
//!
//! Devices are "modern" virtio: one memory window each, and interrupts as
//! messages (MSI-X), so no interrupt lines are needed. Every disk has a
//! thread of its own, so processors go on while it reads.

use super::Ram;
use crate::whp::Interrupter;
use std::fs::File;
use std::os::windows::fs::FileExt;
use std::sync::{Arc, Condvar, Mutex};

/// The devices' memory windows: one per slot.
pub const WINDOWS: u64 = 0xc000_0000;
const WINDOW: u64 = 0x8000;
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

struct State {
    config: [u8; 256],
    /// The last write to the window's address asked for its size.
    sizing: bool,
    features: u64,
    accepted: u64,
    select: [u32; 2],
    status: u8,
    config_vector: u16,
    queue: Queue,
    queue_select: u16,
    isr: u8,
    table: [u32; 8],
    /// The guest told of new requests.
    told: bool,
    /// Counts resets: requests from before are forgotten.
    age: u64,
}

pub struct Disk {
    file: File,
    sectors: u64,
    readonly: bool,
    state: Mutex<State>,
    bell: Condvar,
    ram: Ram,
    irq: Interrupter,
    slot: u8,
}

impl Disk {
    pub fn new(slot: u8, path: &str, readonly: bool, ram: Ram, irq: Interrupter) -> Result<Arc<Disk>, String> {
        let file = File::options().read(true).write(!readonly).open(path).map_err(|e| format!("{path}: {e}"))?;
        let sectors = file.metadata().map_err(|e| e.to_string())?.len() / 512;
        let mut c = [0u8; 256];
        let mut put = |at: usize, b: &[u8]| c[at..at + b.len()].copy_from_slice(b);
        put(0, &0x1af4u16.to_le_bytes());
        put(2, &0x1042u16.to_le_bytes()); // a virtio disk
        put(6, &0x10u16.to_le_bytes()); // has capabilities
        put(8, &[1, 0, 0, 1]); // revision 1; storage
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
        put(MSIX, &[0x11, 0, 1, 0]); // two vectors
        put(MSIX + 4, &(TABLE as u32).to_le_bytes());
        put(MSIX + 8, &(PENDING as u32).to_le_bytes());
        let features = F_VERSION_1 | F_BLK_SEG_MAX | F_BLK_FLUSH | if readonly { F_BLK_RO } else { 0 };
        let state = State { config: c, sizing: false, features, accepted: 0, select: [0; 2], status: 0, config_vector: 0xffff, queue: Queue { size: QUEUE, vector: 0xffff, ..Default::default() }, queue_select: 0, isr: 0, table: [0, 0, 0, 1, 0, 0, 0, 1], told: false, age: 0 };
        Ok(Arc::new(Disk { file, sectors, readonly, state: Mutex::new(state), bell: Condvar::new(), ram, irq, slot }))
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
                k if k == MSIX + 3 => s.config[k] = b & 0xc0,
                _ => {}
            }
        }
        if at == 0x10 && size == 4 {
            // (The window stays where it is: the kernel keeps what it finds.)
            s.sizing = v == u32::MAX;
        }
    }

    fn device_config(&self) -> [u8; 64] {
        let mut c = [0u8; 64];
        c[..8].copy_from_slice(&self.sectors.to_le_bytes());
        c[12..16].copy_from_slice(&(QUEUE as u32 - 2).to_le_bytes());
        c[20..24].copy_from_slice(&512u32.to_le_bytes());
        c
    }

    fn read(&self, at: u64, size: usize) -> u64 {
        let mut s = self.state.lock().unwrap();
        let mut regs = [0u8; 0x40];
        let from: &[u8] = match at & !0xfff {
            0 => {
                let q = if s.queue_select == 0 { s.queue } else { Queue::default() };
                let f = (s.features >> (32 * s.select[0].min(2) as u64 % 64)) as u32 * (s.select[0] < 2) as u32;
                let mut put = |at: usize, b: &[u8]| regs[at..at + b.len()].copy_from_slice(b);
                put(0, &s.select[0].to_le_bytes());
                put(4, &f.to_le_bytes());
                put(8, &s.select[1].to_le_bytes());
                put(0x10, &s.config_vector.to_le_bytes());
                put(0x12, &1u16.to_le_bytes());
                put(0x14, &[s.status, 0]);
                put(0x16, &s.queue_select.to_le_bytes());
                put(0x18, &q.size.to_le_bytes());
                put(0x1a, &q.vector.to_le_bytes());
                put(0x1c, &(q.on as u16).to_le_bytes());
                put(0x20, &q.desc.to_le_bytes());
                put(0x28, &q.avail.to_le_bytes());
                put(0x30, &q.used.to_le_bytes());
                &regs
            }
            ISR => {
                regs[0] = std::mem::take(&mut s.isr);
                &regs
            }
            DEVICE => {
                regs = self.device_config();
                &regs
            }
            TABLE => {
                for (i, v) in s.table.iter().enumerate() {
                    regs[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
                }
                &regs
            }
            _ => &regs,
        };
        let k = (at & 0xfff) as usize;
        let mut v = [0u8; 8];
        if k + size <= from.len() {
            v[..size].copy_from_slice(&from[k..k + size]);
        }
        u64::from_le_bytes(v)
    }

    fn write(&self, at: u64, size: usize, v: u64) {
        let mut s = self.state.lock().unwrap();
        let half = |old: u64, high: bool| match (size, high) {
            (8, _) => v,
            (_, false) => old & !0xffff_ffff | v & 0xffff_ffff,
            (_, true) => old & 0xffff_ffff | v << 32,
        };
        let q0 = s.queue_select == 0;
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
                    s.queue = Queue { size: QUEUE, vector: 0xffff, ..Default::default() };
                    s.accepted = 0;
                    s.isr = 0;
                    s.age += 1;
                }
            }
            0x16 => s.queue_select = v as u16,
            0x18 if q0 => s.queue.size = (v as u16).min(QUEUE),
            0x1a if q0 => s.queue.vector = v as u16,
            0x1c if q0 => s.queue.on = v & 1 != 0,
            0x20 | 0x24 if q0 => s.queue.desc = half(s.queue.desc, at == 0x24),
            0x28 | 0x2c if q0 => s.queue.avail = half(s.queue.avail, at == 0x2c),
            0x30 | 0x34 if q0 => s.queue.used = half(s.queue.used, at == 0x34),
            NOTIFY..TABLE => {
                s.told = true;
                self.bell.notify_one();
            }
            _ if (TABLE..TABLE + 32).contains(&at) => s.table[(at - TABLE) as usize / 4] = v as u32,
            _ => {}
        }
    }

    /// Serve requests, for as long as the computer runs.
    pub fn serve(&self) {
        let (mut next, mut age) = (0u16, 0u64);
        let mut s = self.state.lock().unwrap();
        loop {
            while !s.told {
                s = self.bell.wait(s).unwrap();
            }
            s.told = false;
            let q = s.queue;
            if s.age != age {
                (next, age) = (0, s.age);
            }
            drop(s);
            let mut done = 0;
            if q.on && q.size > 0 {
                while self.ram.get::<u16>(q.avail + 2) != next {
                    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                    let head = self.ram.get::<u16>(q.avail + 4 + (next % q.size) as u64 * 2);
                    let n = self.request(&q, head);
                    let used = self.ram.get::<u16>(q.used + 2);
                    let e = q.used + 4 + (used % q.size) as u64 * 8;
                    self.ram.put(e, head as u32);
                    self.ram.put(e + 4, n);
                    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                    self.ram.put(q.used + 2, used.wrapping_add(1));
                    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                    next = next.wrapping_add(1);
                    done += 1;
                }
            }
            s = self.state.lock().unwrap();
            if done > 0 && s.age == age && self.ram.get::<u16>(q.avail) & 1 == 0 {
                s.isr |= 1;
                let v = q.vector as usize;
                if s.config[MSIX + 3] & 0xc0 == 0x80 && v < 2 && s.table[v * 4 + 3] & 1 == 0 {
                    self.irq.message(s.table[v * 4], s.table[v * 4 + 2]);
                }
            }
        }
    }

    /// One request (a chain of buffers): bytes written to the guest.
    fn request(&self, q: &Queue, head: u16) -> u32 {
        let mut parts = Vec::with_capacity(8);
        let mut at = head;
        loop {
            let d = q.desc + (at % q.size) as u64 * 16;
            let (addr, len, flags): (u64, u32, u16) = (self.ram.get(d), self.ram.get(d + 8), self.ram.get(d + 12));
            parts.push((addr, len as usize, flags & 2 != 0));
            if flags & 1 == 0 || parts.len() > q.size as usize {
                break;
            }
            at = self.ram.get(d + 14);
        }
        let Some((&(first, _, _), &(last, last_len, _))) = parts.first().zip(parts.last()).filter(|_| parts.len() > 1) else { return 0 };
        let (kind, sector): (u32, u64) = (self.ram.get(first), self.ram.get(first + 8));
        let mut offset = sector * 512;
        let mut wrote = 1;
        let mut ok = 0u8;
        for &(addr, len, to_guest) in &parts[1..parts.len() - 1] {
            let Some(b) = self.ram.bytes(addr, len) else {
                ok = 1;
                break;
            };
            match (kind, to_guest) {
                (0, true) => {
                    let mut k = 0;
                    while k < len {
                        match self.file.seek_read(&mut b[k..], offset + k as u64) {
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
                        match self.file.seek_write(&b[k..], offset + k as u64) {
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
    pub disks: Vec<Arc<Disk>>,
    address: Mutex<u32>,
}

impl Bus {
    pub fn new(disks: Vec<Arc<Disk>>) -> Bus {
        Bus { disks, address: Mutex::new(0) }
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
            Some((slot, at)) => self.disks.iter().find(|d| d.slot == slot).map_or(u32::MAX, |d| d.config_read(at)),
            None => u32::MAX,
        };
        v >> (8 * (port & 3))
    }

    pub fn port_write(&self, port: u16, size: usize, v: u32) {
        if port == 0xcf8 && size == 4 {
            *self.address.lock().unwrap() = v;
        } else if let (0xcfc.., Some((slot, at))) = (port, self.target()) {
            if let Some(d) = self.disks.iter().find(|d| d.slot == slot) {
                d.config_write(at + (port & 3) as usize, size, v);
            }
        }
    }

    fn at(&self, gpa: u64) -> Option<(&Disk, u64)> {
        let o = gpa.checked_sub(WINDOWS)?;
        self.disks.iter().find(|d| d.slot as u64 == o / WINDOW).map(|d| (&**d, o % WINDOW))
    }

    pub fn read(&self, gpa: u64, size: usize) -> Option<u64> {
        self.at(gpa).map(|(d, at)| d.read(at, size))
    }

    pub fn write(&self, gpa: u64, size: usize, v: u64) -> bool {
        self.at(gpa).map(|(d, at)| d.write(at, size, v)).is_some()
    }
}

/// The bus for ACPI: a host bridge, and what addresses are its.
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
    crs.extend([0x79, 0]);
    // (Lengths count themselves; two bytes hold up to 4095.)
    let long = |b: Vec<u8>| {
        let n = b.len() + 2;
        [vec![0x40 | (n & 15) as u8, (n >> 4) as u8], b].concat()
    };
    let buffer = [vec![0x11], long([vec![0x0a, crs.len() as u8], crs].concat())].concat();
    let device = [&b"PCI0"[..], &[0x08], b"_HID", &[0x0c, 0x41, 0xd0, 0x0a, 0x03], &[0x08], b"_CRS", &buffer].concat();
    let device = [vec![0x5b, 0x82], long(device)].concat();
    [vec![0x10], long([&b"\\_SB_"[..], &device].concat())].concat()
}
