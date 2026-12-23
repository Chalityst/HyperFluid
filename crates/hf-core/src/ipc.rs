//! Kernel objects shared by file descriptors (and by processes): pipes,
//! Unix-domain sockets, eventfd, timerfd and epoll, plus the readiness
//! model that `poll`, `select`, `epoll` and every blocking call share.
//!
//! A blocking call that cannot proceed returns [`EBLOCK`]; the process
//! layer then parks the thread on a [`Wait`] and reruns the call once the
//! wait is ready.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::{Rc, Weak};

use crate::vfs::errno::*;
use crate::vfs::Fd;
use crate::waits::{changed, key_of, reshaped, Needs};

pub const POLLIN: i16 = 1;
pub const POLLOUT: i16 = 4;
pub const POLLERR: i16 = 8;
pub const POLLHUP: i16 = 16;
pub const POLLNVAL: i16 = 32;
pub const POLLRDHUP: i16 = 0x2000;

pub const EPOLLET: u32 = 1 << 31;
pub const EPOLLONESHOT: u32 = 1 << 30;

/// The guest's virtual clock: monotonic nanoseconds, shared by everything
/// in one emulated system. See the process layer for how it advances.
pub type Clock = Rc<Cell<u64>>;

fn would_block(nonblock: bool) -> i64 {
    if nonblock {
        EAGAIN
    } else {
        EBLOCK
    }
}

// ------------------------------------------------------------------ pipes

/// Capacity of a pipe (or socket direction) buffer, as on Linux.
pub const PIPE_CAP: usize = 64 * 1024;

/// A byte queue with reader/writer counts: a pipe, or one direction of a
/// socket. In packet mode (datagram and seqpacket sockets) message
/// boundaries are kept. Descriptors in flight (`SCM_RIGHTS`) ride along,
/// attached to the byte where the message that carried them starts.
#[derive(Default)]
pub struct Pipe {
    buf: VecDeque<u8>,
    /// Message lengths, in packet mode.
    msgs: Option<VecDeque<usize>>,
    /// Bytes ever consumed: the stream position of `buf[0]`.
    head: u64,
    /// Descriptors in flight, by the stream position they are attached to.
    rights: VecDeque<(u64, Vec<Fd>)>,
    readers: usize,
    writers: usize,
    /// Bumped on every change, for edge-triggered epoll.
    gen: u64,
    /// Between sockets: who was at the sending end when they connected.
    from: Option<Peer>,
}

/// `struct ucred`: pid, effective uid and gid.
pub type Peer = [u32; 3];

impl Pipe {
    pub fn new(packet: bool) -> Rc<RefCell<Pipe>> {
        Rc::new(RefCell::new(Pipe { msgs: packet.then(VecDeque::new), ..Default::default() }))
    }

    fn readable(&self) -> bool {
        match &self.msgs {
            Some(m) => !m.is_empty(),
            None => !self.buf.is_empty(),
        }
    }

    fn space(&self) -> usize {
        PIPE_CAP - self.buf.len()
    }

    /// `FIONREAD`: bytes queued (in packet mode, the next message's size).
    pub fn pending(&self) -> usize {
        match &self.msgs {
            Some(m) => m.front().copied().unwrap_or(0),
            None => self.buf.len(),
        }
    }

    /// Read-side readiness: data, or EOF once every writer is gone.
    fn rx_events(&self) -> i16 {
        (if self.readable() { POLLIN } else { 0 }) | (if self.writers == 0 { POLLHUP } else { 0 })
    }

    /// Write-side readiness: room, or an error once every reader is gone.
    fn tx_events(&self) -> i16 {
        if self.readers == 0 {
            POLLERR
        } else if self.space() > 0 {
            POLLOUT
        } else {
            0
        }
    }
}

/// One end of a pipe. Copies (dup, fork) and drops (close, exit, exec with
/// O_CLOEXEC) keep the reader/writer counts that give EOF and EPIPE.
pub struct PipeEnd {
    pipe: Rc<RefCell<Pipe>>,
    pub write: bool,
}

impl PipeEnd {
    pub fn new(pipe: &Rc<RefCell<Pipe>>, write: bool) -> Self {
        let mut p = pipe.borrow_mut();
        if write {
            p.writers += 1;
        } else {
            p.readers += 1;
        }
        p.gen += 1;
        changed(key_of(&*p));
        Self { pipe: pipe.clone(), write }
    }

    pub fn read(&self, buf: &mut [u8], nonblock: bool) -> Result<usize, i64> {
        // A plain read discards descriptors in flight, as on Linux.
        self.recv(buf, nonblock, false).map(|r| r.0)
    }

    pub fn write(&self, data: &[u8], nonblock: bool) -> Result<usize, i64> {
        self.send(data, Vec::new(), nonblock)
    }

    /// Read bytes plus any descriptors attached to them. A stream read
    /// never crosses into the next message that carried descriptors.
    /// With `peek` the data stays queued (and descriptors aren't taken).
    pub fn recv(&self, buf: &mut [u8], nonblock: bool, peek: bool) -> Result<(usize, Vec<Fd>), i64> {
        let mut p = self.pipe.borrow_mut();
        if !p.readable() {
            return if p.writers == 0 || (buf.is_empty() && p.msgs.is_none()) { Ok((0, Vec::new())) } else { Err(would_block(nonblock)) };
        }
        let p = &mut *p;
        let head = p.head;
        let here = p.rights.front().is_some_and(|r| r.0 == head);
        // (bytes to hand out, bytes to consume)
        let (n, used) = match &p.msgs {
            // One message per read; what doesn't fit is discarded.
            Some(msgs) => {
                let len = msgs[0];
                (len.min(buf.len()), len)
            }
            None => {
                let next = p.rights.iter().map(|r| r.0).find(|&at| at > head);
                let room = next.map_or(usize::MAX, |at| (at - head) as usize);
                let n = buf.len().min(p.buf.len()).min(room);
                (n, n)
            }
        };
        for (d, s) in buf.iter_mut().zip(p.buf.iter()).take(n) {
            *d = *s;
        }
        if peek {
            return Ok((n, Vec::new()));
        }
        p.buf.drain(..used);
        if let Some(m) = &mut p.msgs {
            m.pop_front();
        }
        p.head += used as u64;
        p.gen += 1;
        changed(key_of(p));
        let fds = if here && (used > 0 || p.msgs.is_some()) { p.rights.pop_front().unwrap().1 } else { Vec::new() };
        // Descriptors attached to bytes that are gone now (never happens
        // unless a message was empty) are dropped.
        while p.rights.front().is_some_and(|r| r.0 < p.head) {
            p.rights.pop_front();
        }
        Ok((n, fds))
    }

    /// Write bytes, attaching `fds` to the first one. Stream writes may be
    /// partial; packet writes go in whole or not at all.
    pub fn send(&self, data: &[u8], fds: Vec<Fd>, nonblock: bool) -> Result<usize, i64> {
        let mut p = self.pipe.borrow_mut();
        if p.readers == 0 {
            return Err(EPIPE);
        }
        let p = &mut *p;
        let at = p.head + p.buf.len() as u64;
        let n = if let Some(msgs) = &mut p.msgs {
            if data.len() > PIPE_CAP {
                return Err(EMSGSIZE);
            }
            if PIPE_CAP - p.buf.len() < data.len() {
                return Err(would_block(nonblock));
            }
            p.buf.extend(data);
            msgs.push_back(data.len());
            data.len()
        } else {
            let space = p.space();
            if space == 0 {
                return Err(would_block(nonblock));
            }
            let n = space.min(data.len());
            p.buf.extend(&data[..n]);
            n
        };
        // (A stream needs at least one byte to carry descriptors.)
        if !fds.is_empty() && (n > 0 || p.msgs.is_some()) {
            p.rights.push_back((at, fds));
        }
        p.gen += 1;
        changed(key_of(p));
        Ok(n)
    }

    pub fn pending(&self) -> usize {
        self.pipe.borrow().pending()
    }

    pub fn ready(&self) -> Ready {
        Ready::Pipe(self.pipe.clone(), self.write)
    }
}

impl Clone for PipeEnd {
    fn clone(&self) -> Self {
        Self::new(&self.pipe, self.write)
    }
}

impl Drop for PipeEnd {
    fn drop(&mut self) {
        let mut p = self.pipe.borrow_mut();
        if self.write {
            p.writers -= 1;
        } else {
            p.readers -= 1;
        }
        p.gen += 1;
        changed(key_of(&*p));
    }
}

// ------------------------------------------------------------------ readiness

/// What a descriptor's readiness depends on. Holds the shared object, not
/// the descriptor, so it never keeps a pipe end open.
#[derive(Clone)]
pub enum Ready {
    /// Regular files, devices, the terminal: always ready.
    Always,
    Pipe(Rc<RefCell<Pipe>>, bool),
    Sock { rx: Option<Rc<RefCell<Pipe>>>, tx: Option<Rc<RefCell<Pipe>>> },
    /// A socket that is neither connected nor listening.
    Unconnected,
    Listen(Rc<RefCell<Listener>>),
    Event(Rc<RefCell<EventFd>>),
    Timer(Rc<RefCell<TimerFd>>),
    Signal(Rc<RefCell<SignalFd>>),
    Epoll(Rc<RefCell<Epoll>>),
    /// A binder process (and the thread asking, for a blocking read).
    Binder(Rc<crate::binder::Ctx>, u64, Option<u64>),
    /// A goldfish pipe connection: readable when the host has answered.
    Gpu(crate::gpu::ConnRef),
    /// The virtual Bluetooth controller: readable when it has answered.
    Bt(crate::bt::Ref),
    Fuse(crate::fuse::Ref),
    Watch(crate::watch::Ref),
    /// A socket of the host's (see [`crate::inet`]).
    Net(crate::inet::Ref),
    /// An open input device.
    Input(crate::input::Ref),
    /// A sound device: writable when a block's worth of room is there.
    Snd(crate::snd::Ref, Clock),
}

impl Ready {
    /// Current `poll` events (callers mask with what they asked for).
    pub fn revents(&self) -> i16 {
        self.revents_at(0)
    }

    fn revents_at(&self, depth: u32) -> i16 {
        match self {
            Ready::Always => POLLIN | POLLOUT,
            Ready::Pipe(p, write) => {
                let p = p.borrow();
                if *write {
                    p.tx_events()
                } else {
                    p.rx_events()
                }
            }
            Ready::Sock { rx, tx } => {
                let r = rx.as_ref().map(|p| p.borrow().rx_events() & POLLIN).unwrap_or(0);
                let rx_closed = rx.as_ref().is_none_or(|p| p.borrow().writers == 0);
                let tx_closed = tx.as_ref().is_none_or(|p| p.borrow().readers == 0);
                let w = tx.as_ref().map(|p| p.borrow().tx_events() & POLLOUT).unwrap_or(0);
                let mut ev = r | w;
                if rx_closed {
                    ev |= POLLIN | POLLRDHUP; // reads return EOF
                }
                if rx_closed && tx_closed {
                    ev |= POLLHUP;
                }
                ev
            }
            Ready::Unconnected => POLLOUT,
            Ready::Gpu(c) => POLLOUT | if c.borrow().readable() { POLLIN } else { 0 },
            Ready::Bt(c) => POLLOUT | if c.borrow().readable() { POLLIN } else { 0 },
            Ready::Fuse(c) => POLLOUT | if c.borrow().readable() { POLLIN } else { 0 },
            Ready::Watch(c) => if c.borrow().readable() { POLLIN } else { 0 },
            Ready::Net(c) => c.borrow().revents(),
            Ready::Input(c) => POLLOUT | if c.borrow().readable() { POLLIN } else { 0 },
            Ready::Snd(c, now) => if c.borrow().room_at().is_some_and(|t| t <= now.get()) { POLLOUT } else { 0 },
            Ready::Listen(l) => {
                if l.borrow().backlog.is_empty() {
                    0
                } else {
                    POLLIN
                }
            }
            Ready::Event(e) => e.borrow().revents(),
            Ready::Signal(s) => {
                if s.borrow().queue.is_empty() {
                    0
                } else {
                    POLLIN
                }
            }
            Ready::Timer(t) => {
                if t.borrow().expirations() > 0 {
                    POLLIN
                } else {
                    0
                }
            }
            Ready::Binder(c, p, t) => {
                if c.has_work(*p, *t) {
                    POLLIN
                } else {
                    0
                }
            }
            Ready::Epoll(e) => {
                if depth < 4 && e.borrow().any_ready(depth + 1) {
                    POLLIN
                } else {
                    0
                }
            }
        }
    }

    /// A counter that changes whenever readiness may have changed.
    pub fn gen(&self) -> u64 {
        match self {
            Ready::Pipe(p, _) => p.borrow().gen,
            Ready::Sock { rx, tx } => {
                rx.as_ref().map_or(0, |p| p.borrow().gen).wrapping_add(tx.as_ref().map_or(0, |p| p.borrow().gen << 32))
            }
            Ready::Listen(l) => l.borrow().gen,
            Ready::Event(e) => e.borrow().gen,
            Ready::Signal(s) => s.borrow().gen,
            Ready::Timer(t) => t.borrow().gen.wrapping_add(t.borrow().expirations()),
            Ready::Binder(c, ..) => c.gen(),
            Ready::Gpu(c) => c.borrow().replied(),
            Ready::Bt(c) => c.borrow().gen,
            Ready::Fuse(c) => c.borrow().gen,
            Ready::Watch(c) => c.borrow().gen,
            Ready::Net(c) => c.borrow().gen,
            Ready::Input(c) => c.borrow().gen,
            Ready::Snd(c, _) => c.borrow().written(),
            Ready::Always | Ready::Unconnected | Ready::Epoll(_) => 0,
        }
    }

    /// Is this the same underlying object?
    pub fn same(&self, other: &Ready) -> bool {
        match (self, other) {
            (Ready::Pipe(a, x), Ready::Pipe(b, y)) => Rc::ptr_eq(a, b) && x == y,
            (Ready::Sock { rx: a, tx: c }, Ready::Sock { rx: b, tx: d }) => {
                let eq = |x: &Option<Rc<RefCell<Pipe>>>, y: &Option<Rc<RefCell<Pipe>>>| match (x, y) {
                    (Some(x), Some(y)) => Rc::ptr_eq(x, y),
                    (None, None) => true,
                    _ => false,
                };
                eq(a, b) && eq(c, d)
            }
            (Ready::Listen(a), Ready::Listen(b)) => Rc::ptr_eq(a, b),
            (Ready::Event(a), Ready::Event(b)) => Rc::ptr_eq(a, b),
            (Ready::Signal(a), Ready::Signal(b)) => Rc::ptr_eq(a, b),
            (Ready::Timer(a), Ready::Timer(b)) => Rc::ptr_eq(a, b),
            (Ready::Epoll(a), Ready::Epoll(b)) => Rc::ptr_eq(a, b),
            (Ready::Gpu(a), Ready::Gpu(b)) => Rc::ptr_eq(a, b),
            (Ready::Bt(a), Ready::Bt(b)) => Rc::ptr_eq(a, b),
            (Ready::Fuse(a), Ready::Fuse(b)) => Rc::ptr_eq(a, b),
            (Ready::Watch(a), Ready::Watch(b)) => Rc::ptr_eq(a, b),
            (Ready::Net(a), Ready::Net(b)) => Rc::ptr_eq(a, b),
            (Ready::Input(a), Ready::Input(b)) => Rc::ptr_eq(a, b),
            (Ready::Snd(a, _), Ready::Snd(b, _)) => Rc::ptr_eq(a, b),
            (Ready::Binder(a, p, t), Ready::Binder(b, q, u)) => Rc::ptr_eq(a, b) && p == q && t == u,
            (Ready::Always, Ready::Always) | (Ready::Unconnected, Ready::Unconnected) => true,
            _ => false,
        }
    }

    /// Its name in diagnostics.
    pub fn kind(&self) -> String {
        match self {
            Ready::Always => "always".into(),
            Ready::Pipe(..) => "pipe".into(),
            Ready::Sock { .. } => "socket".into(),
            Ready::Unconnected => "unconnected".into(),
            Ready::Listen(_) => "listener".into(),
            Ready::Event(_) => "eventfd".into(),
            Ready::Timer(_) => "timerfd".into(),
            Ready::Signal(_) => "signalfd".into(),
            Ready::Epoll(e) => format!("epoll of {:?}", e.borrow().list.iter().filter(|i| i.reportable().is_some()).map(|i| i.ready.kind()).collect::<Vec<_>>()),
            Ready::Binder(c, p, t) => format!("binder ({})", c.describe(*p, *t)),
            Ready::Gpu(_) => "gpu".into(),
            Ready::Bt(_) => "bluetooth".into(),
            Ready::Fuse(_) => "fuse".into(),
            Ready::Watch(_) => "inotify".into(),
            Ready::Net(_) => "internet socket".into(),
            Ready::Input(_) => "input".into(),
            Ready::Snd(..) => "sound".into(),
        }
    }

    /// What has to change for this to become ready.
    pub fn needs(&self, now: u64, out: &mut Needs) {
        self.needs_at(now, out, 0)
    }

    fn needs_at(&self, now: u64, out: &mut Needs, depth: u32) {
        match self {
            Ready::Always | Ready::Unconnected => {}
            Ready::Pipe(p, _) => out.keys.push(p.as_ptr() as usize),
            Ready::Sock { rx, tx } => out.keys.extend(rx.iter().chain(tx).map(|p| p.as_ptr() as usize)),
            Ready::Listen(l) => out.keys.push(l.as_ptr() as usize),
            Ready::Event(e) => out.keys.push(e.as_ptr() as usize),
            Ready::Signal(s) => out.keys.push(s.as_ptr() as usize),
            Ready::Timer(t) => {
                out.keys.push(t.as_ptr() as usize);
                match t.borrow().deadline {
                    Some(d) if d > now => out.deadlines.push(d),
                    // Expired, and not read: an edge-triggered waiter sees
                    // each further interval.
                    Some(_) => out.always = true,
                    None => {}
                }
            }
            Ready::Binder(_, p, _) => out.keys.push(crate::binder::key(*p)),
            Ready::Gpu(_) => out.always = true,
            Ready::Bt(c) => out.keys.push(c.as_ptr() as usize),
            Ready::Fuse(c) => out.keys.push(c.as_ptr() as usize),
            Ready::Watch(c) => out.keys.push(c.as_ptr() as usize),
            Ready::Net(c) => out.keys.push(c.as_ptr() as usize),
            Ready::Input(c) => out.keys.push(c.as_ptr() as usize),
            // (Without a time, another thread has to do something first.)
            Ready::Snd(c, _) => match c.borrow().room_at() {
                Some(d) if d > now => out.deadlines.push(d),
                _ => out.always = true,
            },
            Ready::Epoll(e) => {
                out.keys.push(e.as_ptr() as usize);
                if depth < 4 {
                    e.borrow().list.iter().filter(|i| !i.disabled).for_each(|i| i.ready.needs_at(now, out, depth + 1));
                }
            }
        }
    }

    /// When this becomes ready by itself as time passes (an armed timer).
    pub fn deadline(&self) -> Option<u64> {
        self.deadline_at(0)
    }

    fn deadline_at(&self, depth: u32) -> Option<u64> {
        match self {
            Ready::Timer(t) => t.borrow().deadline,
            Ready::Snd(c, _) => c.borrow().room_at(),
            Ready::Epoll(e) if depth < 4 => e.borrow().list.iter().filter(|i| !i.disabled).filter_map(|i| i.ready.deadline_at(depth + 1)).min(),
            _ => None,
        }
    }
}

/// A blocked thread's condition: `ready` reports one of `events`.
#[derive(Clone)]
pub struct Wait {
    pub ready: Ready,
    pub events: i16,
}

impl Wait {
    pub fn is_ready(&self) -> bool {
        self.ready.revents() & (self.events | POLLERR | POLLHUP) != 0
    }
}

// ------------------------------------------------------------------ eventfd

pub struct EventFd {
    count: u64,
    semaphore: bool,
    gen: u64,
}

impl EventFd {
    pub fn new(initial: u64, semaphore: bool) -> Rc<RefCell<EventFd>> {
        Rc::new(RefCell::new(EventFd { count: initial, semaphore, gen: 0 }))
    }

    pub fn read(&mut self, buf: &mut [u8], nonblock: bool) -> Result<usize, i64> {
        if buf.len() < 8 {
            return Err(EINVAL);
        }
        if self.count == 0 {
            return Err(would_block(nonblock));
        }
        let v = if self.semaphore { 1 } else { self.count };
        self.count -= v;
        self.gen += 1;
        changed(key_of(self));
        buf[..8].copy_from_slice(&v.to_le_bytes());
        Ok(8)
    }

    pub fn write(&mut self, data: &[u8], nonblock: bool) -> Result<usize, i64> {
        if data.len() < 8 {
            return Err(EINVAL);
        }
        let v = u64::from_le_bytes(data[..8].try_into().unwrap());
        if v == u64::MAX {
            return Err(EINVAL);
        }
        if self.count.checked_add(v).is_none_or(|c| c > u64::MAX - 1) {
            return Err(would_block(nonblock));
        }
        self.count += v;
        self.gen += 1;
        changed(key_of(self));
        Ok(8)
    }

    fn revents(&self) -> i16 {
        (if self.count > 0 { POLLIN } else { 0 }) | (if self.count < u64::MAX - 1 { POLLOUT } else { 0 })
    }
}

// ------------------------------------------------------------------ signalfd

/// `signalfd`: signals in `mask` sent to the process queue here instead of
/// interrupting it, and are read as `struct signalfd_siginfo`.
pub struct SignalFd {
    pub mask: u64,
    /// (signal, code, sender pid, status)
    queue: VecDeque<(u32, i32, u32, i32)>,
    gen: u64,
}

impl SignalFd {
    pub fn new(mask: u64) -> Rc<RefCell<SignalFd>> {
        Rc::new(RefCell::new(SignalFd { mask, queue: VecDeque::new(), gen: 0 }))
    }

    /// Queue `sig` (standard signals don't stack: one pending at a time).
    pub fn post(&mut self, sig: u32, code: i32, pid: u32, status: i32) {
        if sig >= 32 || !self.queue.iter().any(|q| q.0 == sig) {
            self.queue.push_back((sig, code, pid, status));
            self.gen += 1;
        changed(key_of(self));
        }
    }

    pub fn read(&mut self, buf: &mut [u8], nonblock: bool) -> Result<usize, i64> {
        if buf.len() < 128 {
            return Err(EINVAL);
        }
        if self.queue.is_empty() {
            return Err(would_block(nonblock));
        }
        let mut n = 0;
        while n + 128 <= buf.len() {
            let Some((sig, code, pid, status)) = self.queue.pop_front() else { break };
            let b = &mut buf[n..n + 128];
            b.fill(0);
            b[0..4].copy_from_slice(&sig.to_le_bytes()); // ssi_signo
            b[8..12].copy_from_slice(&code.to_le_bytes()); // ssi_code
            b[12..16].copy_from_slice(&pid.to_le_bytes()); // ssi_pid
            b[40..44].copy_from_slice(&status.to_le_bytes()); // ssi_status
            n += 128;
        }
        self.gen += 1;
        changed(key_of(self));
        Ok(n)
    }
}

// ------------------------------------------------------------------ timerfd

/// A timer on the virtual clock. Expirations are computed from the clock,
/// so nothing has to "fire" it.
pub struct TimerFd {
    clock: Clock,
    /// Offset of CLOCK_REALTIME over the monotonic clock (for absolute times).
    realtime_offset: Option<u64>,
    /// Next expiry, in monotonic nanoseconds.
    deadline: Option<u64>,
    interval: u64,
    gen: u64,
}

impl TimerFd {
    pub fn new(clock: &Clock, realtime_offset: Option<u64>) -> Rc<RefCell<TimerFd>> {
        Rc::new(RefCell::new(TimerFd { clock: clock.clone(), realtime_offset, deadline: None, interval: 0, gen: 0 }))
    }

    fn expirations(&self) -> u64 {
        let now = self.clock.get();
        match self.deadline {
            Some(d) if now >= d => {
                1 + (now - d).checked_div(self.interval).unwrap_or(0)
            }
            _ => 0,
        }
    }

    pub fn read(&mut self, buf: &mut [u8], nonblock: bool) -> Result<usize, i64> {
        if buf.len() < 8 {
            return Err(EINVAL);
        }
        let n = self.expirations();
        if n == 0 {
            return Err(would_block(nonblock));
        }
        self.deadline = match self.deadline {
            Some(d) if self.interval > 0 => Some(d + n * self.interval),
            _ => None,
        };
        self.gen += 1;
        reshaped(key_of(self));
        buf[..8].copy_from_slice(&n.to_le_bytes());
        Ok(8)
    }

    /// (interval, time left) in nanoseconds.
    pub fn get(&self) -> (u64, u64) {
        let left = self.deadline.map_or(0, |d| d.saturating_sub(self.clock.get()).max(1));
        (self.interval, left)
    }

    /// `timerfd_settime`: arm (value > 0) or disarm. Returns the old setting.
    pub fn set(&mut self, absolute: bool, interval: u64, value: u64) -> (u64, u64) {
        let old = self.get();
        let now = self.clock.get();
        self.interval = interval;
        self.deadline = if value == 0 {
            None
        } else if absolute {
            Some(value.saturating_sub(self.realtime_offset.unwrap_or(0)))
        } else {
            Some(now.saturating_add(value))
        };
        self.gen += 1;
        reshaped(key_of(self));
        old
    }
}

// ------------------------------------------------------------------ epoll

pub struct Interest {
    pub fd: i64,
    pub ready: Ready,
    pub events: u32,
    pub data: u64,
    last_gen: Option<u64>,
    disabled: bool,
}

impl Interest {
    /// Events to report now (level-triggered), before edge/oneshot rules.
    fn current(&self) -> u32 {
        let want = self.events as u16 as i16 | POLLERR | POLLHUP;
        (self.ready.revents() & want) as u16 as u32
    }

    fn reportable(&self) -> Option<u32> {
        if self.disabled {
            return None;
        }
        let ev = self.current();
        if ev == 0 {
            return None;
        }
        // Edge-triggered: only when something changed since the last report.
        if self.events & EPOLLET != 0 && self.last_gen == Some(self.ready.gen()) {
            return None;
        }
        Some(ev)
    }
}

#[derive(Default)]
pub struct Epoll {
    pub list: Vec<Interest>,
}

impl Epoll {
    pub fn new() -> Rc<RefCell<Epoll>> {
        Rc::new(RefCell::new(Epoll::default()))
    }

    /// `epoll_ctl`: 1 = ADD, 2 = DEL, 3 = MOD.
    pub fn ctl(&mut self, op: u64, fd: i64, ready: Ready, events: u32, data: u64) -> Result<(), i64> {
        let pos = self.list.iter().position(|i| i.fd == fd && i.ready.same(&ready));
        reshaped(key_of(self));
        match (op, pos) {
            (1, Some(_)) => Err(EEXIST),
            (1, None) => {
                self.list.push(Interest { fd, ready, events, data, last_gen: None, disabled: false });
                Ok(())
            }
            (2, Some(k)) => {
                self.list.remove(k);
                Ok(())
            }
            (3, Some(k)) => {
                let i = &mut self.list[k];
                (i.events, i.data, i.last_gen, i.disabled) = (events, data, None, false);
                Ok(())
            }
            (2 | 3, None) => Err(ENOENT),
            _ => Err(EINVAL),
        }
    }

    /// A watched socket connected, began to listen or was shut down: it is
    /// the same file, so it stays watched, as what it now is.
    pub fn moved(&mut self, fd: i64, before: &Ready, after: &Ready) {
        let mut any = false;
        for i in self.list.iter_mut().filter(|i| i.fd == fd && i.ready.same(before)) {
            (i.ready, i.last_gen, any) = (after.clone(), None, true);
        }
        if any {
            reshaped(key_of(self));
        }
    }

    fn any_ready(&self, _depth: u32) -> bool {
        self.list.iter().any(|i| i.reportable().is_some())
    }

    /// Up to `max` ready (events, data) pairs, applying edge-triggered and
    /// one-shot rules. `alive` drops registrations whose descriptor was closed.
    pub fn collect(&mut self, max: usize, alive: impl Fn(i64, &Ready) -> bool) -> Vec<(u32, u64)> {
        self.list.retain(|i| alive(i.fd, &i.ready));
        let mut out = Vec::new();
        for i in &mut self.list {
            if out.len() >= max {
                break;
            }
            if let Some(ev) = i.reportable() {
                out.push((ev, i.data));
                i.last_gen = Some(i.ready.gen());
                if i.events & EPOLLONESHOT != 0 {
                    i.disabled = true;
                }
            }
        }
        out
    }
}

// ------------------------------------------------------------------ unix sockets

pub const SOCK_STREAM: u32 = 1;
pub const SOCK_DGRAM: u32 = 2;
pub const SOCK_SEQPACKET: u32 = 5;

/// A listening socket's queue of accepted-but-not-yet-taken connections.
pub struct Listener {
    pub backlog: VecDeque<Sock>,
    pub stype: u32,
    pub name: String,
    gen: u64,
    /// Who called `listen`.
    by: Peer,
    /// A bound datagram socket: senders write into its receive queue.
    dgram: Option<PipeEnd>,
}

/// Bound names ("/guest/path", or "@abstract") of listening sockets, shared
/// by every process. Weak: a name frees up once its listener is closed.
pub type Registry = Rc<RefCell<HashMap<String, Weak<RefCell<Listener>>>>>;

#[derive(Clone)]
pub enum Sock {
    /// From `socket()`, possibly bound to a name.
    Fresh { stype: u32, name: Option<String> },
    Listening(Rc<RefCell<Listener>>),
    Connected { stype: u32, rx: Option<PipeEnd>, tx: Option<PipeEnd>, name: Option<String>, peer: Option<String> },
}

/// A pseudo-terminal's two directions. It is raw: no echo, no line editing
/// and no signals from control characters.
pub struct Pty {
    to_slave: Rc<RefCell<Pipe>>,
    to_master: Rc<RefCell<Pipe>>,
    /// The slave side until it is opened: the master doesn't see it as hung
    /// up before.
    unopened: Option<Sock>,
}

impl Pty {
    /// The master side, and what to open slaves from.
    pub fn new() -> (Sock, Pty) {
        let (to_slave, to_master) = (Pipe::new(false), Pipe::new(false));
        let side = |rx: &Rc<RefCell<Pipe>>, tx: &Rc<RefCell<Pipe>>| Sock::Connected { stype: SOCK_STREAM, rx: Some(PipeEnd::new(rx, false)), tx: Some(PipeEnd::new(tx, true)), name: None, peer: None };
        let (master, slave) = (side(&to_master, &to_slave), side(&to_slave, &to_master));
        (master, Pty { to_slave, to_master, unopened: Some(slave) })
    }

    pub fn slave(&mut self) -> Sock {
        self.unopened.take().unwrap_or_else(|| Sock::Connected {
            stype: SOCK_STREAM,
            rx: Some(PipeEnd::new(&self.to_slave, false)),
            tx: Some(PipeEnd::new(&self.to_master, true)),
            name: None,
            peer: None,
        })
    }

    /// Has the master been closed?
    pub fn hung_up(&self) -> bool {
        self.to_slave.borrow().writers == 0
    }
}

impl Listener {
    /// A listener not created by a guest `listen` (services HyperFluid
    /// itself provides); publish it in a [`Registry`] to make it reachable.
    pub fn new(stype: u32, name: &str) -> Rc<RefCell<Listener>> {
        Rc::new(RefCell::new(Listener { backlog: VecDeque::new(), stype, name: name.into(), gen: 0, by: [1, 0, 0], dgram: None }))
    }
}

impl Sock {
    /// Two connected sockets (`socketpair`, or both sides of a `connect`).
    pub fn pair(stype: u32, a_name: Option<String>, b_name: Option<String>) -> (Sock, Sock) {
        let packet = stype != SOCK_STREAM;
        let (ab, ba) = (Pipe::new(packet), Pipe::new(packet));
        let a = Sock::Connected {
            stype,
            rx: Some(PipeEnd::new(&ba, false)),
            tx: Some(PipeEnd::new(&ab, true)),
            name: a_name.clone(),
            peer: b_name.clone(),
        };
        let b = Sock::Connected { stype, rx: Some(PipeEnd::new(&ab, false)), tx: Some(PipeEnd::new(&ba, true)), name: b_name, peer: a_name };
        (a, b)
    }

    /// Tell the other side who has this one, for good (`SO_PEERCRED`
    /// doesn't follow the descriptor).
    pub fn sent_by(&self, who: Peer) {
        if let Sock::Connected { tx: Some(tx), .. } = self {
            tx.pipe.borrow_mut().from = Some(who);
        }
    }

    /// Who the other side was when the two connected.
    pub fn peer_cred(&self) -> Option<Peer> {
        match self {
            Sock::Connected { rx: Some(rx), .. } => rx.pipe.borrow().from,
            _ => None,
        }
    }

    pub fn stype(&self) -> u32 {
        match self {
            Sock::Fresh { stype, .. } | Sock::Connected { stype, .. } => *stype,
            Sock::Listening(l) => l.borrow().stype,
        }
    }

    pub fn name(&self) -> Option<String> {
        match self {
            Sock::Fresh { name, .. } | Sock::Connected { name, .. } => name.clone(),
            Sock::Listening(l) => Some(l.borrow().name.clone()),
        }
    }

    pub fn ready(&self) -> Ready {
        match self {
            Sock::Fresh { .. } => Ready::Unconnected,
            Sock::Listening(l) => Ready::Listen(l.clone()),
            Sock::Connected { rx, tx, .. } => Ready::Sock { rx: rx.as_ref().map(|e| e.pipe.clone()), tx: tx.as_ref().map(|e| e.pipe.clone()) },
        }
    }

    /// `listen`: turn a bound socket into a listener and publish its name.
    pub fn listen(&mut self, reg: &Registry, by: Peer) -> Result<(), i64> {
        let (stype, name) = match self {
            Sock::Listening(_) => return Ok(()),
            Sock::Connected { .. } => return Err(EINVAL),
            Sock::Fresh { stype, name } => (*stype, name.clone().ok_or(EINVAL)?), // (no autobind)
        };
        if stype == SOCK_DGRAM {
            return Err(EOPNOTSUPP);
        }
        let l = Rc::new(RefCell::new(Listener { backlog: VecDeque::new(), stype, name: name.clone(), gen: 0, by, dgram: None }));
        reg.borrow_mut().insert(name, Rc::downgrade(&l));
        *self = Sock::Listening(l);
        Ok(())
    }

    /// `bind` of a datagram socket: it gets a receive queue, published
    /// under `name` so that sockets connecting to the name send into it
    /// (logd's `/dev/socket/logdw`). The returned entry keeps it reachable.
    pub fn bind_dgram(&mut self, reg: &Registry, name: &str) -> Rc<RefCell<Listener>> {
        let q = Pipe::new(true);
        let l = Rc::new(RefCell::new(Listener { backlog: VecDeque::new(), stype: SOCK_DGRAM, name: name.into(), gen: 0, by: [1, 0, 0], dgram: Some(PipeEnd::new(&q, true)) }));
        reg.borrow_mut().insert(name.into(), Rc::downgrade(&l));
        *self = Sock::Connected { stype: SOCK_DGRAM, rx: Some(PipeEnd::new(&q, false)), tx: None, name: Some(name.into()), peer: None };
        l
    }

    /// `connect` to a listening name.
    pub fn connect(&mut self, reg: &Registry, to: &str, by: Peer) -> Result<(), i64> {
        let stype = match self {
            Sock::Fresh { stype, .. } => *stype,
            Sock::Connected { .. } => return Err(EISCONN),
            Sock::Listening(_) => return Err(EINVAL),
        };
        let l = reg.borrow().get(to).and_then(Weak::upgrade).ok_or(ECONNREFUSED)?;
        let mut l = l.borrow_mut();
        if l.stype != stype {
            return Err(EPROTOTYPE);
        }
        if let Some(q) = &l.dgram {
            // To a bound datagram socket: send into its queue.
            *self = Sock::Connected { stype, rx: None, tx: Some(q.clone()), name: self.name(), peer: Some(l.name.clone()) };
            return Ok(());
        }
        let (client, server) = Sock::pair(stype, self.name(), Some(l.name.clone()));
        client.sent_by(by);
        server.sent_by(l.by);
        l.backlog.push_back(server);
        l.gen += 1;
        changed(key_of(&*l));
        *self = client;
        Ok(())
    }

    /// `accept`: take the next connection.
    pub fn accept(&self, nonblock: bool) -> Result<Sock, i64> {
        let Sock::Listening(l) = self else { return Err(EINVAL) };
        let mut l = l.borrow_mut();
        let s = l.backlog.pop_front().ok_or_else(|| would_block(nonblock))?;
        l.gen += 1;
        changed(key_of(&*l));
        Ok(s)
    }

    /// `shutdown`: 0 = no more reads, 1 = no more writes, 2 = both.
    pub fn shutdown(&mut self, how: u64) -> Result<(), i64> {
        let Sock::Connected { rx, tx, .. } = self else { return Err(ENOTCONN) };
        match how {
            0 => *rx = None,
            1 => *tx = None,
            2 => (*rx, *tx) = (None, None),
            _ => return Err(EINVAL),
        }
        Ok(())
    }

    pub fn read(&self, buf: &mut [u8], nonblock: bool) -> Result<usize, i64> {
        self.recv(buf, nonblock, false).map(|r| r.0)
    }

    pub fn write(&self, data: &[u8], nonblock: bool) -> Result<usize, i64> {
        self.send(data, Vec::new(), nonblock)
    }

    pub fn recv(&self, buf: &mut [u8], nonblock: bool, peek: bool) -> Result<(usize, Vec<Fd>), i64> {
        match self {
            Sock::Connected { rx: Some(rx), .. } => rx.recv(buf, nonblock, peek),
            Sock::Connected { rx: None, .. } => Ok((0, Vec::new())),
            _ => Err(ENOTCONN),
        }
    }

    pub fn send(&self, data: &[u8], fds: Vec<Fd>, nonblock: bool) -> Result<usize, i64> {
        match self {
            Sock::Connected { tx: Some(tx), .. } => tx.send(data, fds, nonblock),
            Sock::Connected { tx: None, .. } => Err(EPIPE),
            _ => Err(ENOTCONN),
        }
    }

    /// `FIONREAD`.
    pub fn pending(&self) -> usize {
        match self {
            Sock::Connected { rx: Some(rx), .. } => rx.pending(),
            _ => 0,
        }
    }
}
