//! Sockets between the guest's programs and the host (virtio-vsock).
//!
//! Android's emulator parts reach the host's services at port 5000 this
//! way, except for graphics: a connection there is a pipe as
//! `/dev/goldfish_pipe` has them. Nothing listens on other ports.

use super::goldfish::Remote;
use super::pci::{Settings, Virtio, Worker};
use super::Ram;
use crate::whp::Interrupter;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SLOT: u8 = 9;
const HOST: u64 = 2;
const GUEST: u64 = 3;
/// A packet's header, and the most data in one packet to the guest.
const HEADER: usize = 44;
const MOST: usize = 2048;
/// What the guest may send ahead.
const ROOM: u32 = 1 << 20;

const REQUEST: u16 = 1;
const RESPONSE: u16 = 2;
const RESET: u16 = 3;
const SHUTDOWN: u16 = 4;
const DATA: u16 = 5;
const CREDIT: u16 = 6;
const ASK_CREDIT: u16 = 7;

struct Link {
    pipe: Remote,
    /// Bytes from the guest: so far, and as it was last told.
    got: u32,
    told: u32,
    /// Bytes to the guest: so far, taken by its program, and its room.
    sent: u32,
    taken: u32,
    room: u32,
}

/// A connection: the guest's port and the host's.
type Key = (u32, u32);

fn packet(key: Key, op: u16, got: u32, data: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(HEADER + data.len());
    p.extend(HOST.to_le_bytes());
    p.extend(GUEST.to_le_bytes());
    for v in [key.1, key.0, data.len() as u32] {
        p.extend(v.to_le_bytes());
    }
    for v in [1, op] {
        p.extend(v.to_le_bytes());
    }
    for v in [0, ROOM, got] {
        p.extend(v.to_le_bytes());
    }
    p.extend(data);
    p
}

pub fn start(ram: Ram, irq: Interrupter, mut open: impl FnMut(&Arc<Virtio>) -> Remote + Send + 'static) -> Arc<Virtio> {
    let mut own = [0; 64];
    own[..8].copy_from_slice(&GUEST.to_le_bytes());
    let dev = Virtio::new(SLOT, (19, 7), 0, Settings::Fixed(own), 3, ram, irq);
    let mut w = Worker::new(dev.clone());
    std::thread::spawn(move || {
        let mut links: HashMap<Key, Link> = HashMap::new();
        let mut out: VecDeque<Vec<u8>> = VecDeque::new();
        // Refusals: some programs try again at once for ever, so these
        // take their time.
        let mut later: VecDeque<(Instant, Key)> = VecDeque::new();
        loop {
            let left = later.front().map(|l| l.0.saturating_duration_since(Instant::now()));
            if !w.wait(left) {
                links.clear();
                out.clear();
                later.clear();
            }
            while later.front().is_some_and(|l| l.0 <= Instant::now()) {
                out.extend(later.pop_front().map(|l| packet(l.1, RESET, 0, &[])));
            }
            let mut any = false;
            while let Some(r) = w.take(1) {
                let mut p = Vec::new();
                r.parts.iter().filter(|b| !b.2).for_each(|b| p.extend_from_slice(ram.bytes(b.0, b.1).unwrap_or_default()));
                w.done(1, &r, 0);
                any = true;
                if p.len() < HEADER {
                    continue;
                }
                let u = |k: usize| u32::from_le_bytes(p[k..k + 4].try_into().unwrap());
                let (key, op) = ((u(16), u(20)), (u(28) >> 16) as u16);
                if op == REQUEST {
                    if key.1 == 5000 && u(28) as u16 == 1 {
                        links.insert(key, Link { pipe: open(&w.dev), got: 0, told: 0, sent: 0, taken: 0, room: 0 });
                        out.push_back(packet(key, RESPONSE, 0, &[]));
                    } else {
                        later.push_back((Instant::now() + Duration::from_millis(100), key));
                    }
                }
                let Some(l) = links.get_mut(&key) else {
                    if !matches!(op, REQUEST | RESET) {
                        out.push_back(packet(key, RESET, 0, &[]));
                    }
                    continue;
                };
                (l.room, l.taken) = (u(36), u(40));
                match op {
                    DATA => {
                        let data = p.split_off(HEADER);
                        l.got = l.got.wrapping_add(data.len() as u32);
                        l.pipe.write(data);
                    }
                    ASK_CREDIT => out.push_back(packet(key, CREDIT, l.got, &[])),
                    SHUTDOWN | RESET => {
                        links.remove(&key);
                        if op == SHUTDOWN {
                            out.push_back(packet(key, RESET, 0, &[]));
                        }
                    }
                    _ => {}
                }
            }
            if any {
                w.tell(1);
            }
            links.retain(|key, l| {
                loop {
                    let room = l.room.saturating_sub(l.sent.wrapping_sub(l.taken)) as usize;
                    let Some(data) = l.pipe.read(room.min(MOST)) else {
                        out.push_back(packet(*key, RESET, l.got, &[]));
                        return false;
                    };
                    if data.is_empty() {
                        break;
                    }
                    l.sent = l.sent.wrapping_add(data.len() as u32);
                    l.told = l.got;
                    out.push_back(packet(*key, DATA, l.got, &data));
                }
                if l.got.wrapping_sub(l.told) > ROOM / 4 {
                    l.told = l.got;
                    out.push_back(packet(*key, CREDIT, l.got, &[]));
                }
                true
            });
            let mut any = false;
            while !out.is_empty() {
                // (The guest tells when it has given more buffers.)
                let Some(r) = w.take(0) else { break };
                let p = out.pop_front().unwrap_or_default();
                let mut k = 0;
                for b in r.parts.iter().filter(|b| b.2) {
                    let n = b.1.min(p.len() - k);
                    if let Some(to) = ram.bytes(b.0, n) {
                        to.copy_from_slice(&p[k..k + n]);
                    }
                    k += n;
                }
                w.done(0, &r, k as u32);
                any = true;
            }
            if any {
                w.tell(0);
            }
        }
    });
    dev
}
