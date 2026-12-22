//! inotify: notices that files changed.
//!
//! Watches can be set on anything, but only changes in shared storage are
//! reported ([`tell`] is asked about those alone): there apps show folders
//! that others write to. Nothing here has needed the rest.

use crate::waits::{changed, key_of};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::rc::{Rc, Weak};

const EAGAIN: i64 = 11;
const EINVAL: i64 = 22;

pub const CLOSE_WRITE: u32 = 0x8;
pub const MOVED_FROM: u32 = 0x40;
pub const MOVED_TO: u32 = 0x80;
pub const CREATE: u32 = 0x100;
pub const DELETE: u32 = 0x200;
const DELETE_SELF: u32 = 0x400;
const MOVE_SELF: u32 = 0x800;
const Q_OVERFLOW: u32 = 0x4000;
const IGNORED: u32 = 0x8000;
const MASK_ADD: u32 = 0x2000_0000;
pub const ISDIR: u32 = 0x4000_0000;
/// As `/proc/sys/fs/inotify/max_queued_events`.
const MAX_EVENTS: usize = 16384;

pub type Ref = Rc<RefCell<Queue>>;
/// Every open inotify descriptor.
pub type Hub = Rc<RefCell<Vec<Weak<RefCell<Queue>>>>>;

/// What an inotify descriptor watches, and has to report.
#[derive(Default)]
pub struct Queue {
    /// Watch number -> real path, events wanted.
    watches: BTreeMap<i32, (String, u32)>,
    last: i32,
    events: VecDeque<Vec<u8>>,
    pub gen: u64,
}

pub fn open(hub: &Hub) -> Ref {
    let q = Ref::default();
    let mut h = hub.borrow_mut();
    h.retain(|w| w.strong_count() > 0);
    h.push(Rc::downgrade(&q));
    q
}

/// `what` happened to `path` (real, absolute). `cookie` joins the halves
/// of a move.
pub fn tell(hub: &Hub, path: &str, what: u32, cookie: u32) {
    let Some((dir, name)) = path.rsplit_once('/') else { return };
    for q in hub.borrow().iter().filter_map(Weak::upgrade) {
        q.borrow_mut().told(path, dir, name, what, cookie);
    }
}

/// A number for a move.
pub fn cookie() -> u32 {
    thread_local!(static LAST: Cell<u32> = const { Cell::new(0) });
    LAST.with(|l| {
        l.set(l.get().wrapping_add(1).max(1));
        l.get()
    })
}

impl Queue {
    pub fn add(&mut self, path: String, mask: u32) -> i32 {
        if let Some((n, w)) = self.watches.iter_mut().find(|(_, w)| w.0 == path) {
            w.1 = if mask & MASK_ADD != 0 { w.1 | mask } else { mask };
            return *n;
        }
        self.last += 1;
        self.watches.insert(self.last, (path, mask));
        self.last
    }

    pub fn remove(&mut self, watch: i32) -> Result<(), i64> {
        self.watches.remove(&watch).ok_or(EINVAL)?;
        self.push(watch, IGNORED, 0, "");
        Ok(())
    }

    fn told(&mut self, path: &str, dir: &str, name: &str, what: u32, cookie: u32) {
        let kind = what & !ISDIR;
        let own = match kind {
            DELETE => DELETE_SELF,
            MOVED_FROM => MOVE_SELF,
            CLOSE_WRITE => CLOSE_WRITE,
            _ => 0,
        };
        let hits: Vec<(i32, u32, bool)> = self
            .watches
            .iter()
            .filter_map(|(&n, (p, mask))| match () {
                _ if p == dir && mask & kind != 0 => Some((n, what, true)),
                _ if p == path && (mask & own != 0 || own == DELETE_SELF) => Some((n, mask & own, false)),
                _ => None,
            })
            .collect();
        for (n, what, named) in hits {
            if named || what != 0 {
                self.push(n, what, if named { cookie } else { 0 }, if named { name } else { "" });
            }
            if !named && own == DELETE_SELF {
                let _ = self.remove(n);
            }
        }
    }

    fn push(&mut self, watch: i32, what: u32, cookie: u32, name: &str) {
        let (watch, what, cookie, name) = match self.events.len() {
            n if n < MAX_EVENTS => (watch, what, cookie, name),
            MAX_EVENTS => (-1, Q_OVERFLOW, 0, ""),
            _ => return,
        };
        // The name ends in at least one NUL, and is padded to 16 bytes.
        let len = if name.is_empty() { 0 } else { (name.len() + 1).next_multiple_of(16) };
        let mut e: Vec<u8> = [watch as u32, what, cookie, len as u32].iter().flat_map(|v| v.to_le_bytes()).collect();
        e.extend(name.as_bytes());
        e.resize(16 + len, 0);
        self.events.push_back(e);
        self.announce();
    }

    fn announce(&mut self) {
        self.gen += 1;
        changed(key_of(self));
    }

    pub fn readable(&self) -> bool {
        !self.events.is_empty()
    }

    /// As many whole events as fit.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, i64> {
        if self.events.is_empty() {
            return Err(EAGAIN);
        }
        let mut n = 0;
        while let Some(e) = self.events.front().filter(|e| n + e.len() <= buf.len()) {
            buf[n..n + e.len()].copy_from_slice(e);
            n += e.len();
            self.events.pop_front();
        }
        if n == 0 {
            return Err(EINVAL);
        }
        self.announce();
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_go_to_who_watches() {
        let hub = Hub::default();
        let q = open(&hub);
        let all = 0xfff;
        assert_eq!(["/a", "/a/d", "/a"].map(|p| q.borrow_mut().add(p.into(), all)), [1, 2, 1]);
        tell(&hub, "/b/x", CREATE, 0);
        let mut b = [0; 256];
        assert_eq!(q.borrow_mut().read(&mut b), Err(EAGAIN));
        tell(&hub, "/a/x", CREATE, 0);
        assert_eq!(q.borrow_mut().read(&mut b[..20]), Err(EINVAL));
        assert_eq!(q.borrow_mut().read(&mut b), Ok(32));
        assert_eq!((b[0], b[5], b[12], b[16], b[17]), (1, 1, 16, b'x', 0));
        // A watched folder goes: its parent's watch, its own, and its end.
        tell(&hub, "/a/d", DELETE | ISDIR, 0);
        assert_eq!(q.borrow_mut().read(&mut b), Ok(32 + 16 + 16));
        assert_eq!((b[0], b[32], b[48], b[53]), (1, 2, 2, 0x80));
        assert_eq!(q.borrow_mut().remove(2), Err(EINVAL));
        drop(q);
        open(&hub);
        assert_eq!(hub.borrow().len(), 1);
    }
}
