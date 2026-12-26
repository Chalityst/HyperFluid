//! Touch, keys and (in desktop mode) a mouse for the guest: virtio input
//! devices, fed by [`crate::input`] with what happens in the window.
//!
//! [`crate::input`] belongs to the window's thread; there a [`Hands`] reads
//! its events as a program would, and hands them to the devices.

use super::pci::{Settings, Virtio, Worker};
use super::Ram;
use crate::input::{self, Kind, Now, Reply};
use crate::whp::Interrupter;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// The first of their PCI slots.
const SLOT: u8 = 10;
/// More events than this wait for nobody.
const MOST: usize = 4096;

/// To look into the guest: `HF_SYSRQ=<seconds>:<codes>` presses Alt+SysRq and
/// a key (`50` is M: memory; `38` is L: what runs), one a second, and Linux
/// writes the answer on its console (with `--append
/// "sysrq_always_enabled loglevel=7"`).
const SYSRQ: u16 = 99;
fn asked() -> Option<(u64, Vec<u16>)> {
    let v = std::env::var("HF_SYSRQ").ok()?;
    let (at, keys) = v.split_once(':')?;
    Some((at.parse().ok()?, keys.split(',').filter_map(|k| k.parse().ok()).collect()))
}

fn ask_linux(to: Feed) {
    let Some((at, keys)) = asked() else { return };
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(at));
        for k in keys {
            to.sysrq(k);
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    });
}

/// Where a device's events go.
#[derive(Clone)]
pub struct Feed {
    kind: Kind,
    dev: Arc<Virtio>,
    /// Type, code and value of each.
    events: Arc<Mutex<VecDeque<[u8; 8]>>>,
}

impl Feed {
    /// Ask Linux itself for something (31 is S: write everything down).
    pub fn sysrq(&self, key: u16) {
        for (code, down) in [(56, 1), (SYSRQ, 1), (key, 1), (key, 0), (SYSRQ, 0), (56, 0)] {
            let mut e = [0u8; 8];
            e[0] = 1;
            e[2..4].copy_from_slice(&u16::to_le_bytes(code));
            e[4] = down;
            self.events.lock().unwrap().extend([e, [0; 8]]);
        }
        self.dev.poke();
    }
}

/// What a device says of itself, asked as Linux programs ask.
fn settings(kind: Kind, sysrq: bool) -> HashMap<[u8; 2], Vec<u8>> {
    let c = input::open(kind);
    let ask = |nr: u64| match c.borrow_mut().ioctl(2 << 30 | 128 << 16 | 0x45 << 8 | nr, |_| Err(0)) {
        Ok(Reply::Data(d)) => d,
        _ => Vec::new(),
    };
    let mut all = HashMap::new();
    let mut name = ask(0x06);
    name.pop();
    all.insert([1, 0], name);
    all.insert([3, 0], ask(0x02));
    all.insert([0x10, 0], ask(0x09));
    let types = ask(0x20);
    for t in 1..0x20u8 {
        if types[t as usize / 8] >> (t % 8) & 1 != 0 {
            // (Repeating has settings and no codes, but must not be empty.)
            let mut codes = if t == 0x14 { vec![3] } else { ask(0x20 + t as u64) };
            codes.truncate(codes.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1));
            all.insert([0x11, t], codes);
        }
    }
    for axis in 0..0x40u8 {
        // Value, then minimum, maximum, fuzz, flat, resolution.
        let a = ask(0x40 + axis as u64);
        if a.len() == 24 {
            all.insert([0x12, axis], a[4..].to_vec());
        }
    }
    if let (Kind::Keyboard, true, Some(keys)) = (kind, sysrq, all.get_mut(&[0x11, 1])) {
        keys[SYSRQ as usize / 8] |= 1 << (SYSRQ % 8);
    }
    all.retain(|_, v| v.iter().any(|b| *b != 0));
    all
}

pub fn start(ram: Ram, irq: Interrupter, sysrq: bool) -> Vec<(Arc<Virtio>, Feed)> {
    let kinds = [Kind::Touch, Kind::Keyboard, Kind::Mouse];
    // (A phone has the mouse too, for apps made for one.)
    kinds.iter().zip(SLOT..).map(|(&kind, slot)| device(kind, slot, ram, irq, sysrq || asked().is_some())).collect()
}

fn device(kind: Kind, slot: u8, ram: Ram, irq: Interrupter, sysrq: bool) -> (Arc<Virtio>, Feed) {
    let dev = Virtio::new(slot, (18, 9), 0, Settings::Asked(settings(kind, sysrq)), 2, ram, irq);
    let events: Arc<Mutex<VecDeque<[u8; 8]>>> = Default::default();
    let (mut w, from) = (Worker::new(dev.clone()), events.clone());
    let begun = Instant::now();
    let trace = std::env::var("HF_INPUT").is_ok_and(|v| v == "2");
    std::thread::spawn(move || loop {
        w.wait(None);
        let mut any = false;
        let mut n = 0;
        let mut events = from.lock().unwrap();
        if !w.ready(0) {
            events.clear();
        }
        while !events.is_empty() {
            // (The guest tells when it has given more buffers.)
            let Some(r) = w.take(0) else { break };
            let e = events.pop_front().unwrap_or_default();
            ram.put(r.parts[0].0, e);
            w.done(0, &r, 8);
            n += 1;
            any = true;
        }
        if trace && (n > 0 || !events.is_empty()) {
            eprintln!("[input] {:.3} {kind:?}: {n} events, {} wait; {}", begun.elapsed().as_secs_f64(), events.len(), w.about(0));
        }
        drop(events);
        if any {
            w.tell(0);
        }
        // Lights to switch on: there are none.
        let mut any = false;
        while let Some(r) = w.take(1) {
            w.done(1, &r, 0);
            any = true;
        }
        if any {
            w.tell(1);
        }
    });
    let feed = Feed { kind, dev: dev.clone(), events };
    if kind == Kind::Keyboard {
        ask_linux(feed.clone());
    }
    (dev, feed)
}

/// The window's side.
pub struct Hands {
    feeds: Vec<(Feed, input::Ref)>,
    begun: Instant,
}

impl Hands {
    /// (On the window's thread.)
    pub fn new(feeds: Vec<Feed>, begun: Instant) -> Hands {
        // (Android 17 is the only one that starts this way.)
        input::set_gain(Some(37));
        input::paced();
        Hands { feeds: feeds.into_iter().map(|f| (input::open(f.kind), f)).map(|(c, f)| (f, c)).collect(), begun }
    }

    /// Hand on what the window posted. True if it was closed.
    pub fn deliver(&mut self) -> bool {
        // (The guest stamps events itself, with its own clock.)
        let t = self.begun.elapsed().as_nanos() as u64;
        let closed = input::deliver(Now { mono: t, real: t, host: t });
        for (f, c) in &self.feeds {
            let mut b = [0u8; 24 * 64];
            let mut any = false;
            while let Ok(n) = c.borrow_mut().read(&mut b) {
                let mut q = f.events.lock().unwrap();
                if q.len() < MOST {
                    q.extend(b[..n].chunks_exact(24).map(|e| <[u8; 8]>::try_from(&e[16..]).unwrap()));
                }
                any = true;
            }
            if any {
                f.dev.poke();
            }
        }
        closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_say_what_they_are() {
        let t = settings(Kind::Touch, false);
        assert_eq!(t[&[1, 0]], b"virtio_input_multi_touch_1");
        assert_eq!(t[&[0x10, 0]][0], 2, "on the display itself");
        assert_eq!(t[&[0x12, 0x35]].len(), 20);
        assert_eq!(t[&[0x12, 0x35]][4..8], (crate::device::current().width as i32 - 1).to_le_bytes());
        assert!(!t.contains_key(&[0x11, 0x14]) && !t.contains_key(&[0x12, 0]));
        let k = settings(Kind::Keyboard, false);
        assert!(k.contains_key(&[0x11, 1]) && k.contains_key(&[0x11, 0x14]) && !k.contains_key(&[0x10, 0]));
        assert!(k.values().all(|v| v.len() <= 128));
    }
}
