//! What blocked threads wait for, indexed, so that a thread switch looks
//! only at threads whose wait may be over.
//!
//! Android keeps well over a thousand threads blocked, and switches threads
//! thousands of times a second. Instead of asking every thread each time:
//!
//! - Every object a wait can depend on (pipe, eventfd, timer, listener,
//!   signalfd, epoll set, binder process) calls [`changed`] with its key
//!   whenever its readiness may have changed.
//! - A thread that blocks is looked at once by the next switch, and if it
//!   really has to wait, is registered under the keys it depends on and
//!   under its deadline.
//! - A switch looks at the threads registered under the changed keys, those
//!   whose deadline has passed, and those of processes that got a signal.
//!
//! Entries are never searched for and removed when a thread wakes: each
//! wait has a number, and an entry whose number is no longer the thread's
//! is dropped when it turns up. An extra look is harmless; a missing one
//! would hang a thread. `HF_SCHED=check` does the full scan after each
//! switch as well, and reports any thread it finds that this missed.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap};

/// What a waiter is registered under: the object's address (even), or for
/// binder see [`crate::binder::key`].
pub type Key = usize;

thread_local! {
    // (One guest per host thread. Another guest's keys on the same thread
    // would only cause extra looks.)
    static CHANGED: RefCell<Vec<Key>> = const { RefCell::new(Vec::new()) };
}

/// Readiness of the object `key` may have changed.
pub fn changed(key: Key) {
    // (Objects may be dropped while the thread ends.)
    let _ = CHANGED.try_with(|c| {
        let mut c = c.borrow_mut();
        if c.last() != Some(&key) {
            if c.len() >= 1 << 16 {
                c.sort_unstable();
                c.dedup();
            }
            c.push(key);
        }
    });
}

/// Did anything change that [`take_changed`] will tell?
pub fn any_changed() -> bool {
    CHANGED.with(|c| !c.borrow().is_empty())
}

/// As [`changed`], and what its waiters depend on may be different now (a
/// timer was set, an epoll set got another member).
pub fn reshaped(key: Key) {
    changed(key | 1);
}

/// The key of an object inside its `Rc<RefCell<_>>`.
pub fn key_of<T>(object: &T) -> Key {
    object as *const T as usize
}

/// Who has more than its own priority because an app waits for it: counts
/// by (is a process, its id).
type Lifts = HashMap<(bool, u64), u32>;

thread_local! {
    static LIFTS: RefCell<Lifts> = RefCell::default();
    /// The running thread is not a background one (see [`set_front`]).
    static FRONT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While it lives, a thread (or every thread of a process) counts as a
/// foreground one. Binder calls carry it, as they carry the caller's priority
/// on Linux: else an app would wait for the turn of a background service.
#[derive(Debug, PartialEq)]
pub struct Lift((bool, u64));

impl Lift {
    pub fn thread(tid: u64) -> Lift {
        Self::new((false, tid))
    }

    pub fn process(pid: u64) -> Lift {
        Self::new((true, pid))
    }

    fn new(who: (bool, u64)) -> Lift {
        LIFTS.with(|l| *l.borrow_mut().entry(who).or_insert(0) += 1);
        Lift(who)
    }
}

impl Drop for Lift {
    fn drop(&mut self) {
        let _ = LIFTS.try_with(|l| {
            let mut l = l.borrow_mut();
            if let Some(n) = l.get_mut(&self.0) {
                *n -= 1;
                if *n == 0 {
                    l.remove(&self.0);
                }
            }
        });
    }
}

/// Is thread `tid` of process `pid` lifted?
pub fn lifted(pid: u64, tid: u64) -> bool {
    LIFTS.with(|l| {
        let l = l.borrow();
        !l.is_empty() && (l.contains_key(&(false, tid)) || l.contains_key(&(true, pid)))
    })
}

/// Say whether the thread about to make Binder calls is a foreground one.
pub fn set_front(on: bool) {
    FRONT.with(|f| f.set(on));
}

pub fn front() -> bool {
    FRONT.with(|f| f.get())
}

/// The changes since the last call: (key, reshaped).
pub fn take_changed() -> Vec<(Key, bool)> {
    CHANGED.with(|c| {
        let mut c = c.borrow_mut();
        c.sort_unstable();
        c.dedup();
        c.drain(..).map(|k| (k & !1, k & 1 != 0)).collect()
    })
}

/// What one wait depends on.
#[derive(Default)]
pub struct Needs {
    pub keys: Vec<Key>,
    pub deadlines: Vec<u64>,
    /// On something that doesn't announce its changes.
    pub always: bool,
}

/// One wait of one thread: (pid, tid, the wait's number).
pub type Entry = (u64, u64, u64);

#[derive(Default)]
pub struct Waits {
    watch: HashMap<Key, Vec<Entry>>,
    /// The current wait of each thread that has blocked.
    live: HashMap<u64, u64>,
    due: BinaryHeap<Reverse<(u64, Entry)>>,
    /// Blocked since the last switch: not registered yet.
    pub fresh: Vec<Entry>,
    /// Looked at on every switch.
    pub always: Vec<Entry>,
    /// Processes whose signals changed.
    pub poked: Vec<u64>,
    next: u64,
    /// Parked processes that may have a runnable thread.
    pub runnable: BTreeSet<u64>,
    /// No alarm is due before this.
    pub alarm: Option<u64>,
    /// Priorities that threads were given (missing: the usual one).
    prios: HashMap<u64, Prio>,
    /// The urgent threads (process, thread), most urgent first.
    pub urgent: Vec<(u64, u64)>,
}

/// A thread's priority, as Linux keeps it.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Prio {
    pub nice: i8,
    /// 0: normal, 1: SCHED_FIFO, 2: SCHED_RR, 3: batch, 5: idle.
    pub policy: u8,
    /// The real-time priority, 1 to 99.
    pub rt: u8,
}

impl Prio {
    /// How urgent: 0 for threads that wait for their turn. Android gives
    /// its sound threads a real-time policy or nice -16 and lower.
    fn urgency(self) -> u32 {
        match self.policy {
            1 | 2 => 100 + self.rt as u32,
            0 if self.nice <= -16 => -(self.nice as i32) as u32,
            _ => 0,
        }
    }

    /// Android's THREAD_PRIORITY_BACKGROUND and below: downloads, indexing
    /// and the like. They run when the others leave time. So do all but the
    /// urgent threads of a process that is in the background itself.
    pub fn background(self, process: bool) -> bool {
        self.urgency() == 0 && (process || self.nice >= 10 || matches!(self.policy, 3 | 5))
    }
}

impl Waits {
    /// Thread `tid` starts a wait: its number.
    pub fn begin(&mut self, tid: u64) -> u64 {
        self.next += 1;
        self.live.insert(tid, self.next);
        self.next
    }

    /// The thread exited.
    pub fn forget(&mut self, tid: u64) {
        self.live.remove(&tid);
        if self.prios.remove(&tid).is_some() {
            self.urgent.retain(|u| u.1 != tid);
        }
    }

    pub fn prio(&self, tid: u64) -> Prio {
        self.prios.get(&tid).copied().unwrap_or_default()
    }

    /// Thread `tid` of process `pid` gets priority `p`.
    pub fn set_prio(&mut self, pid: u64, tid: u64, p: Prio) {
        self.prios.insert(tid, p);
        self.urgent.retain(|u| u.1 != tid);
        if p.urgency() > 0 {
            self.enlist((pid, tid));
        }
    }

    /// Put an urgent thread behind the others that are as urgent.
    fn enlist(&mut self, u: (u64, u64)) {
        let mine = self.prio(u.1).urgency();
        let at = self.urgent.iter().position(|o| self.prio(o.1).urgency() < mine).unwrap_or(self.urgent.len());
        self.urgent.insert(at, u);
    }

    /// The urgent thread at `i` runs now: its equals are next.
    pub fn urgent_ran(&mut self, i: usize) {
        let u = self.urgent.remove(i);
        self.enlist(u);
    }

    pub fn current(&self, e: &Entry) -> bool {
        self.live.get(&e.1) == Some(&e.2)
    }

    pub fn register(&mut self, e: Entry, mut needs: Needs) {
        needs.keys.sort_unstable();
        needs.keys.dedup();
        for k in needs.keys {
            let live = &self.live;
            let v = self.watch.entry(k).or_default();
            if v.len() >= 16 && v.len() == v.capacity() {
                v.retain(|x| live.get(&x.1) == Some(&x.2));
            }
            v.push(e);
        }
        if self.due.len() > 1024 && self.due.len() == self.due.capacity() {
            let live = &self.live;
            self.due.retain(|Reverse((_, x))| live.get(&x.1) == Some(&x.2));
        }
        for d in needs.deadlines {
            self.due.push(Reverse((d, e)));
        }
        if needs.always {
            self.always.push(e);
        }
    }

    /// Take the waiters registered under `key`; [`Waits::put_back`] those
    /// that go on waiting.
    pub fn take(&mut self, key: Key) -> Vec<Entry> {
        self.watch.remove(&key).unwrap_or_default()
    }

    pub fn put_back(&mut self, key: Key, v: Vec<Entry>) {
        if !v.is_empty() {
            self.watch.entry(key).or_default().extend(v);
        }
    }

    /// The next wait whose deadline is `now` or earlier.
    pub fn pop_due(&mut self, now: u64) -> Option<Entry> {
        self.due.peek().is_some_and(|Reverse((d, _))| *d <= now).then(|| self.due.pop().unwrap().0 .1)
    }

    /// The earliest deadline, dropping those for which `valid` is false.
    pub fn first_due(&mut self, valid: impl Fn(&Entry) -> bool) -> Option<u64> {
        while let Some(Reverse((d, e))) = self.due.peek() {
            if self.live.get(&e.1) == Some(&e.2) && valid(e) {
                return Some(*d);
            }
            self.due.pop();
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_waits_drop_out() {
        let mut w = Waits::default();
        let a = (1, 10, w.begin(10));
        w.register(a, Needs { keys: vec![8, 8, 16], deadlines: vec![100], always: false });
        assert_eq!(w.take(8), [a], "registered once");
        w.put_back(8, vec![a]);
        assert_eq!(w.first_due(|_| true), Some(100));
        let b = (1, 10, w.begin(10));
        assert!(!w.current(&a) && w.current(&b));
        assert_eq!(w.first_due(|_| true), None, "the first wait is over");
        w.register(b, Needs { deadlines: vec![50, 70], ..Default::default() });
        assert_eq!((w.pop_due(49), w.pop_due(60), w.pop_due(60)), (None, Some(b), None));
        // A key that never changes doesn't collect old waits.
        for _ in 0..10_000 {
            let e = (1, 10, w.begin(10));
            w.register(e, Needs { keys: vec![24], ..Default::default() });
        }
        assert!(w.take(24).len() <= 64);
    }

    #[test]
    fn urgent_threads_go_by_priority_and_take_turns() {
        let mut w = Waits::default();
        let nice = |nice| Prio { nice, ..Prio::default() };
        w.set_prio(1, 10, nice(-10)); // the screen: not urgent
        w.set_prio(1, 11, nice(-16));
        w.set_prio(2, 20, nice(-19));
        w.set_prio(3, 30, Prio { policy: 1, rt: 2, nice: 0 });
        w.set_prio(3, 31, nice(-19));
        assert_eq!(w.urgent, [(3, 30), (2, 20), (3, 31), (1, 11)]);
        w.urgent_ran(1);
        assert_eq!(w.urgent, [(3, 30), (3, 31), (2, 20), (1, 11)]);
        w.set_prio(3, 30, nice(0));
        w.forget(20);
        assert!(nice(10).background(false) && !nice(4).background(false));
        assert!(nice(0).background(true) && !nice(-19).background(true));
        assert_eq!(w.urgent, [(3, 31), (1, 11)]);
        assert_eq!((w.prio(10), w.prio(20)), (nice(-10), Prio::default()));
    }

    #[test]
    fn changes_are_taken_once() {
        take_changed();
        changed(8);
        changed(16);
        changed(8);
        reshaped(32);
        assert_eq!(take_changed(), [(8, false), (16, false), (32, true)]);
        assert_eq!(take_changed(), []);
    }
}
