//! Android's Binder IPC driver (`/dev/binder`, `/dev/hwbinder`,
//! `/dev/vndbinder`), as the kernel provides it to user space.
//!
//! Each open of a binder device is a binder *process*. It publishes local
//! objects (*nodes*, named by the address of their `BBinder`) and holds
//! numbered *refs* (handles) to other processes' nodes; handle 0 is the
//! context manager (`servicemanager`). A transaction is copied straight
//! into the receiver's mmap'ed buffer area, and the objects inside it are
//! translated on the way: a node becomes a handle in the receiver (or back
//! into the node, at its owner), descriptors are duplicated into the
//! receiver, scatter-gather buffers (`BINDER_TYPE_PTR`) are copied along and
//! their parents' pointers fixed up.
//!
//! This module is the driver's state machine. It reaches guest memory only
//! through [`Mem`] (reading the sender's data) and [`Item`]s (bytes for the
//! process layer to store into the receiver, with descriptors to install).
//! Work goes to a thread's own queue (replies, completions) or to the
//! process queue (incoming calls, refcount requests, death notices), which
//! only looper threads with nothing in progress pick up, as on Linux.

use std::cell::{Cell, RefCell, RefMut};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::Rc;

use crate::vfs::errno::*;
use crate::vfs::Fd;
use crate::waits::Lift;

// ---------------------------------------------------------------- ABI

pub const BINDER_WRITE_READ: u64 = 0xc030_6201;
pub const BINDER_SET_MAX_THREADS: u64 = 0x4004_6205;
pub const BINDER_SET_CONTEXT_MGR: u64 = 0x4004_6207;
pub const BINDER_THREAD_EXIT: u64 = 0x4004_6208;
pub const BINDER_VERSION: u64 = 0xc004_6209;
pub const BINDER_SET_CONTEXT_MGR_EXT: u64 = 0x4018_620d;
/// `struct binder_node_debug_info`: the process's next object after `ptr`.
pub const BINDER_GET_NODE_DEBUG_INFO: u64 = 0xc018_620b;
/// `struct binder_node_info_for_ref`: how many hold an object (servicemanager
/// stops lazy services by it).
pub const BINDER_GET_NODE_INFO_FOR_REF: u64 = 0xc018_620c;
/// `struct binder_freeze_info`: pid, enable, timeout_ms.
pub const BINDER_FREEZE: u64 = 0x400c_620e;
/// `struct binder_frozen_status_info`: pid, sync_recv, async_recv.
pub const BINDER_GET_FROZEN_INFO: u64 = 0xc00c_620f;
pub const BINDER_ENABLE_ONEWAY_SPAM_DETECTION: u64 = 0x4004_6210;
/// `struct binder_extended_error`: id, command, param.
pub const BINDER_GET_EXTENDED_ERROR: u64 = 0xc00c_6211;
/// `BINDER_CURRENT_PROTOCOL_VERSION` for 64-bit processes.
pub const PROTOCOL_VERSION: i32 = 8;
/// `binderfs`'s `features` directory: what libbinder asks for by name. Each
/// file holds "1".
pub const FEATURES: [&str; 3] = ["oneway_spam_detection", "extended_error", "freeze_notification"];

/// Commands (`BC_*`), written by user space.
mod bc {
    pub const TRANSACTION: u32 = 0x4040_6300;
    pub const REPLY: u32 = 0x4040_6301;
    pub const FREE_BUFFER: u32 = 0x4008_6303;
    pub const INCREFS: u32 = 0x4004_6304;
    pub const ACQUIRE: u32 = 0x4004_6305;
    pub const RELEASE: u32 = 0x4004_6306;
    pub const DECREFS: u32 = 0x4004_6307;
    pub const INCREFS_DONE: u32 = 0x4010_6308;
    pub const ACQUIRE_DONE: u32 = 0x4010_6309;
    pub const REGISTER_LOOPER: u32 = 0x630b;
    pub const ENTER_LOOPER: u32 = 0x630c;
    pub const EXIT_LOOPER: u32 = 0x630d;
    pub const REQUEST_DEATH_NOTIFICATION: u32 = 0x400c_630e;
    pub const CLEAR_DEATH_NOTIFICATION: u32 = 0x400c_630f;
    pub const DEAD_BINDER_DONE: u32 = 0x4008_6310;
    pub const TRANSACTION_SG: u32 = 0x4048_6311;
    pub const REPLY_SG: u32 = 0x4048_6312;
    pub const REQUEST_FREEZE_NOTIFICATION: u32 = 0x400c_6313;
    pub const CLEAR_FREEZE_NOTIFICATION: u32 = 0x400c_6314;
    pub const FREEZE_NOTIFICATION_DONE: u32 = 0x4008_6315;
}

/// Returns (`BR_*`), read by user space.
pub mod br {
    pub const OK: u32 = 0x7201;
    pub const TRANSACTION_SEC_CTX: u32 = 0x8048_7202;
    pub const TRANSACTION: u32 = 0x8040_7202;
    pub const REPLY: u32 = 0x8040_7203;
    pub const DEAD_REPLY: u32 = 0x7205;
    pub const TRANSACTION_COMPLETE: u32 = 0x7206;
    pub const INCREFS: u32 = 0x8010_7207;
    pub const ACQUIRE: u32 = 0x8010_7208;
    pub const RELEASE: u32 = 0x8010_7209;
    pub const DECREFS: u32 = 0x8010_720a;
    pub const NOOP: u32 = 0x720c;
    pub const SPAWN_LOOPER: u32 = 0x720d;
    pub const DEAD_BINDER: u32 = 0x8008_720f;
    pub const CLEAR_DEATH_NOTIFICATION_DONE: u32 = 0x8008_7210;
    pub const FAILED_REPLY: u32 = 0x7211;
    pub const FROZEN_REPLY: u32 = 0x7212;
    pub const ONEWAY_SPAM_SUSPECT: u32 = 0x7213;
    pub const TRANSACTION_PENDING_FROZEN: u32 = 0x7214;
    pub const FROZEN_BINDER: u32 = 0x8010_7215;
    pub const CLEAR_FREEZE_NOTIFICATION_DONE: u32 = 0x8008_7216;
}

// Object types in a transaction (`B_PACK_CHARS(c1, c2, c3, 0x85)`).
const T_BINDER: u32 = 0x7362_2a85;
const T_WEAK_BINDER: u32 = 0x7762_2a85;
const T_HANDLE: u32 = 0x7368_2a85;
const T_WEAK_HANDLE: u32 = 0x7768_2a85;
const T_FD: u32 = 0x6664_2a85;
const T_FDA: u32 = 0x6664_6185;
const T_PTR: u32 = 0x7074_2a85;

pub const TF_ONE_WAY: u32 = 1;
/// A one-way call that replaces an earlier one still waiting for a frozen
/// process.
pub const TF_UPDATE_TXN: u32 = 0x40;
const FLAT_BINDER_FLAG_TXN_SECURITY_CTX: u32 = 0x1000;
const BINDER_BUFFER_FLAG_HAS_PARENT: u32 = 1;
/// The security context handed to a context manager that asks for one.
const SECCTX: &[u8] = b"u:r:su:s0\0";

fn align8(v: usize) -> usize {
    (v + 7) & !7
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}
fn put32(b: &mut [u8], i: usize, v: u32) {
    b[i..i + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], i: usize, v: u64) {
    b[i..i + 8].copy_from_slice(&v.to_le_bytes());
}

/// The sending process, as the driver sees it.
pub trait Mem {
    fn read(&self, addr: u64, len: u64) -> Result<Vec<u8>, i64>;
    /// A copy of descriptor `fd`, to install in the receiver.
    fn share(&self, fd: i64) -> Result<Fd, i64>;
}

/// A transaction for the receiver: (address, bytes, descriptors by position).
pub type Delivery = (u64, Vec<u8>, Vec<(usize, Fd)>);

/// One return for the reader: `head` goes to the read buffer; `mem`, if
/// any, is a transaction to store at its address in the reader's binder
/// buffer, after installing `fds` and writing each new number (u32) at
/// its byte position.
pub struct Item {
    pub head: Vec<u8>,
    pub mem: Option<Delivery>,
    /// A transaction or reply: a read stops after one.
    pub txn: bool,
}

// ---------------------------------------------------------------- state

type NodeId = usize;
/// (binder process, thread id)
type ThreadId = (u64, u64);

/// `HF_BINDER_TID=<tid>`: trace one thread's binder commands and returns.
fn trace_tid(tid: u64) -> bool {
    thread_local!(static T: Option<u64> = std::env::var("HF_BINDER_TID").ok().and_then(|v| v.parse().ok()));
    T.with(|t| *t == Some(tid))
}

struct Node {
    owner: u64,
    ptr: u64,
    cookie: u64,
    flags: u32,
    dead: bool,
    /// The context manager: its owner holds it for good (never told).
    pinned: bool,
    /// Refs to it, and refs with strong counts.
    weak: u32,
    strong: u32,
    /// What the owner was told (BR_INCREFS / BR_ACQUIRE outstanding).
    told_weak: bool,
    told_strong: bool,
    /// ... and has not confirmed yet (BC_INCREFS_DONE / BC_ACQUIRE_DONE).
    /// Until then it is not told to let go: another of its threads could
    /// do that first, and free the object under the one taking the hold.
    pending_weak: bool,
    pending_strong: bool,
    /// One-way calls to an object are handled one at a time and in order,
    /// whatever the number of threads: one is out (its buffer not freed
    /// yet), and these wait for it.
    one_way_busy: bool,
    one_way: VecDeque<Box<Txn>>,
}

struct Ref {
    node: NodeId,
    strong: u32,
    weak: u32,
    death: Option<u64>,
    /// Told when the object's process freezes or thaws: in [`Proc::freezes`].
    freeze: Option<u64>,
}

/// A `BC_REQUEST_FREEZE_NOTIFICATION`, until its `BR_CLEAR_...DONE`.
struct Freeze {
    cookie: u64,
    frozen: bool,
    /// Cleared: the next notice is the confirmation of that.
    cleared: bool,
    /// Its [`Work::Freeze`] is in the process's queue.
    queued: bool,
    /// Delivered, and not acknowledged (`BC_FREEZE_NOTIFICATION_DONE`): news
    /// waits for that.
    sent: bool,
    resend: bool,
}

enum Frame {
    /// Waiting for the reply to a call this thread made.
    Out,
    /// Handling a call; the reply goes to `from`. (The handler has its
    /// caller's priority until then.)
    In(ThreadId, #[allow(dead_code)] Option<Lift>),
}

#[derive(Default)]
struct Thread {
    todo: Queue,
    stack: Vec<Frame>,
    looper: bool,
    /// Blocked in a read, free to take the process's work.
    waiting: bool,
    /// Why its last call failed: id, BR_ command, -errno.
    error: Option<(u32, u32, i32)>,
}

struct Txn {
    from: Option<ThreadId>,
    /// The sending binder process.
    sender: u64,
    target_ptr: u64,
    cookie: u64,
    code: u32,
    flags: u32,
    sender_pid: u32,
    sender_euid: u32,
    addr: u64,
    bytes: Vec<u8>,
    data_size: u64,
    offsets_size: u64,
    fds: Vec<(usize, Fd)>,
    secctx: Option<u64>,
    /// For a foreground thread's two-way call, until it is read: who should
    /// see to it.
    lift: Option<Lift>,
}

/// Work for a thread or process. Adding to it wakes the process's waiters
/// (see [`crate::waits`]).
#[derive(Default)]
struct Queue {
    q: VecDeque<Work>,
    proc: u64,
}

impl Queue {
    fn push_back(&mut self, w: Work) {
        self.q.push_back(w);
        crate::waits::changed(key(self.proc));
    }
}

impl std::ops::Deref for Queue {
    type Target = VecDeque<Work>;
    fn deref(&self) -> &VecDeque<Work> {
        &self.q
    }
}

impl std::ops::DerefMut for Queue {
    fn deref_mut(&mut self) -> &mut VecDeque<Work> {
        &mut self.q
    }
}

/// What waiters on binder process `proc` register under. (Processes of
/// other devices may share it: they are just looked at too.)
pub fn key(proc: u64) -> usize {
    1 << 63 | (proc as usize) << 4
}

enum Work {
    Complete,
    /// In place of `Complete`: the call waits for a frozen process.
    PendingFrozen,
    /// ... or this sender fills the receiver's buffer.
    SpamSuspect,
    Txn(Box<Txn>),
    Reply(Box<Txn>),
    DeadReply,
    FailedReply,
    /// The process called is frozen.
    FrozenReply,
    /// News of [`Proc::freezes`]' entry.
    Freeze(u64),
    /// BR_INCREFS / ACQUIRE / RELEASE / DECREFS for (ptr, cookie).
    NodeRef(u32, u64, u64),
    DeadBinder(u64),
    ClearDeathDone(u64),
}

/// What a buffer holds, for one of its objects (strongly or weakly).
#[derive(Clone, Copy)]
enum Held {
    /// The receiver's handle.
    Handle(u32),
    /// The receiver's own object, come home: the sender may let go of it
    /// before the receiver has looked.
    Own(NodeId),
}

/// A transaction buffer in a receiver's area, and the temporary refs its
/// objects hold until `BC_FREE_BUFFER`.
struct Alloc {
    len: u64,
    held: Vec<(Held, bool)>,
    /// Holds a one-way call to this object: freeing it lets the next go.
    one_way: Option<NodeId>,
    /// The object a call is for, held until the buffer is freed (the
    /// caller may drop its handle while the call is being handled).
    target: Option<NodeId>,
    /// The process whose one-way call this is.
    async_from: Option<u64>,
}

#[derive(Default)]
struct Proc {
    pid: u64,
    /// The process's effective uid (reported as `sender_euid`).
    euid: u32,
    buf: Option<(u64, u64)>,
    allocs: BTreeMap<u64, Alloc>,
    refs: BTreeMap<u32, Ref>,
    by_node: HashMap<NodeId, u32>,
    nodes: HashMap<u64, NodeId>,
    todo: Queue,
    threads: HashMap<u64, Thread>,
    /// Pool threads the driver may ask for (`BINDER_SET_MAX_THREADS`).
    max_threads: u32,
    /// Asked for (`BR_SPAWN_LOOPER`), not registered yet.
    requested: u32,
    /// Registered so far at the driver's request.
    started: u32,
    /// `BINDER_FREEZE`: two-way calls to it fail and one-way calls wait.
    frozen: bool,
    /// Calls it got while frozen.
    sync_recv: bool,
    async_recv: bool,
    freezes: BTreeMap<u64, Freeze>,
    next_freeze: u64,
    /// `BINDER_ENABLE_ONEWAY_SPAM_DETECTION`: told when it is a suspect.
    spam_detection: bool,
    /// A suspect was found since the buffer last had room again.
    spam_found: bool,
}

impl Proc {
    fn thread(&mut self, tid: u64) -> &mut Thread {
        let proc = self.todo.proc;
        let t = self.threads.entry(tid).or_default();
        t.todo.proc = proc;
        t
    }

    /// Reserve `len` bytes of the receive area (first fit).
    fn alloc(&mut self, len: u64) -> Option<u64> {
        let (base, size) = self.buf?;
        let len = align8(len.max(8) as usize) as u64;
        let mut cur = base;
        for (&a, al) in &self.allocs {
            if a - cur >= len {
                break;
            }
            cur = a + al.len;
        }
        if base + size - cur < len {
            return None;
        }
        self.allocs.insert(cur, Alloc { len, held: Vec::new(), one_way: None, target: None, async_from: None });
        Some(cur)
    }

    /// After a one-way call from process `from` took a buffer: is it filling
    /// the area? As in Linux: once under 20% of the half meant for one-way
    /// calls is free, the first sender with over 50 of them, or a quarter of
    /// the area, is the suspect.
    fn spam_suspect(&mut self, from: u64) -> bool {
        let size = self.buf.map_or(0, |b| b.1);
        let used: u64 = self.allocs.values().filter(|a| a.async_from.is_some()).map(|a| a.len).sum();
        if (size / 2).saturating_sub(used) >= size / 10 {
            self.spam_found = false;
            return false;
        }
        if self.spam_found {
            return false;
        }
        let (n, bytes) = self.allocs.values().filter(|a| a.async_from == Some(from)).fold((0, 0), |(n, b), a| (n + 1, b + a.len));
        self.spam_found = n > 50 || bytes > size / 4;
        self.spam_found
    }

    /// Entry `id` of `freezes` has news.
    fn freeze_news(&mut self, id: u64) {
        let Some(f) = self.freezes.get_mut(&id) else { return };
        if f.sent {
            f.resend = true;
        } else if !f.queued {
            f.queued = true;
            self.todo.push_back(Work::Freeze(id));
        }
    }

    /// The handle `id` belonged to is gone.
    fn drop_freeze(&mut self, id: Option<u64>) {
        if let Some(id) = id {
            self.freezes.remove(&id);
            self.todo.retain(|w| !matches!(w, Work::Freeze(i) if *i == id));
        }
    }
}

#[derive(Default)]
struct State {
    procs: HashMap<u64, Proc>,
    nodes: Vec<Node>,
    mgr: Option<NodeId>,
    /// The thread sending the transaction being built: node reference
    /// changes for its own objects go to that thread, so it takes its
    /// holds before the call returns (and before it can drop the object).
    sending: Option<ThreadId>,
    /// Transactions so far (their ids, in extended errors).
    transactions: u32,
}

/// One binder device (each has its own context manager).
#[derive(Default)]
pub struct Ctx {
    state: RefCell<State>,
    next_proc: Cell<u64>,
    /// Processes closed while the state was busy (see [`BinderFile`]).
    released: RefCell<Vec<u64>>,
    /// Bumped on every change, for edge-triggered epoll.
    gen: Cell<u64>,
}

/// Binder devices by path, shared by every process of the guest.
pub type Hub = Rc<RefCell<HashMap<String, Rc<Ctx>>>>;

/// An open binder device: one binder process. Closing the last descriptor
/// releases it (its nodes die, waiting callers get `BR_DEAD_REPLY`).
pub struct BinderFile {
    pub ctx: Rc<Ctx>,
    pub proc: u64,
}

impl Drop for BinderFile {
    fn drop(&mut self) {
        // Descriptors in flight can be dropped while the state is borrowed.
        match self.ctx.state.try_borrow_mut() {
            Ok(mut s) => s.release(self.proc),
            Err(_) => self.ctx.released.borrow_mut().push(self.proc),
        }
        crate::waits::changed(key(self.proc));
        self.ctx.gen.set(self.ctx.gen.get() + 1);
    }
}

/// Open binder device `path` (one of the three Android ones).
pub fn open(hub: &Hub, path: &str) -> Option<Rc<BinderFile>> {
    // The same devices through binderfs, where Android 14 mounts them.
    let path = path.replacen("/dev/binderfs/", "/dev/", 1);
    let path = path.as_str();
    if !matches!(path, "/dev/binder" | "/dev/hwbinder" | "/dev/vndbinder") {
        return None;
    }
    let ctx = hub.borrow_mut().entry(path.to_string()).or_default().clone();
    let id = ctx.next_proc.get() + 1;
    ctx.next_proc.set(id);
    ctx.state.borrow_mut().procs.insert(id, Proc { todo: Queue { proc: id, ..Default::default() }, ..Default::default() });
    Some(Rc::new(BinderFile { ctx, proc: id }))
}

impl Ctx {
    /// The state, with deferred releases done first.
    fn st(&self) -> RefMut<'_, State> {
        let mut s = self.state.borrow_mut();
        loop {
            let ids: Vec<u64> = self.released.borrow_mut().drain(..).collect();
            if ids.is_empty() {
                break;
            }
            for id in ids {
                s.release(id);
            }
        }
        self.gen.set(self.gen.get() + 1);
        s
    }

    pub fn gen(&self) -> u64 {
        self.gen.get()
    }

    /// Record the guest pid and effective uid of a binder process
    /// (reported as `sender_pid` and `sender_euid`).
    pub fn set_pid(&self, proc: u64, pid: u64, euid: u32) {
        if let Some(p) = self.st().procs.get_mut(&proc) {
            p.pid = pid;
            p.euid = euid;
        }
    }

    pub fn set_max_threads(&self, proc: u64, n: u32) {
        if let Some(p) = self.st().procs.get_mut(&proc) {
            p.max_threads = n;
        }
    }

    pub fn set_spam_detection(&self, proc: u64, on: bool) {
        if let Some(p) = self.st().procs.get_mut(&proc) {
            p.spam_detection = on;
        }
    }

    /// `BINDER_GET_EXTENDED_ERROR`: why `tid`'s last call failed, told once.
    pub fn take_error(&self, proc: u64, tid: u64) -> (u32, u32, i32) {
        self.st().procs.get_mut(&proc).and_then(|p| p.thread(tid).error.take()).unwrap_or((0, br::OK, 0))
    }

    /// `BINDER_FREEZE`, first step: calls to the binder processes of `pid`
    /// stop. False if it has none here.
    pub fn freeze(&self, pid: u64) -> bool {
        let mut s = self.st();
        let mut any = false;
        for p in s.procs.values_mut().filter(|p| p.pid == pid) {
            (p.frozen, p.sync_recv, p.async_recv, any) = (true, false, false, true);
        }
        any
    }

    /// Whether `pid` has calls to finish: some not handled, or not replied
    /// to, or its own that wait for a reply.
    pub fn busy(&self, pid: u64) -> bool {
        let s = self.st();
        let busy = s.procs.iter().any(|(&id, p)| p.pid == pid && s.busy(id));
        busy
    }

    /// `BINDER_FREEZE`'s end: `pid` is frozen, or (again) not.
    pub fn frozen(&self, pid: u64, frozen: bool) -> bool {
        let mut s = self.st();
        let ids: Vec<u64> = s.procs.iter().filter(|(_, p)| p.pid == pid).map(|(&id, _)| id).collect();
        for &id in &ids {
            let p = s.procs.get_mut(&id).unwrap();
            p.frozen = frozen;
            if !frozen {
                (p.sync_recv, p.async_recv) = (false, false);
            }
            s.tell_frozen(id, frozen);
        }
        !ids.is_empty()
    }

    /// `BINDER_FREEZE` gives up: as before it, with no one told.
    pub fn freeze_failed(&self, pid: u64) {
        self.st().procs.values_mut().filter(|p| p.pid == pid).for_each(|p| p.frozen = false);
    }

    /// `BINDER_GET_FROZEN_INFO`: (sync_recv, async_recv) for `pid`.
    pub fn frozen_info(&self, pid: u64) -> Option<(u32, u32)> {
        let s = self.st();
        let mut info = None;
        for (&id, p) in s.procs.iter().filter(|(_, p)| p.pid == pid) {
            let (sync, asy) = info.unwrap_or((0, 0));
            info = Some((sync | p.sync_recv as u32 | (s.busy(id) as u32) << 1, asy | p.async_recv as u32));
        }
        info
    }

    /// `BINDER_GET_NODE_DEBUG_INFO`: the object of `proc` that follows
    /// address `after`, as (ptr, cookie, held strongly, held weakly).
    pub fn next_node(&self, proc: u64, after: u64) -> Option<(u64, u64, bool, bool)> {
        let s = self.st();
        let (&ptr, &n) = s.procs.get(&proc)?.nodes.iter().filter(|(&p, _)| p > after).min()?;
        let n = &s.nodes[n];
        Some((ptr, n.cookie, n.told_strong, n.told_weak))
    }

    /// `BINDER_GET_NODE_INFO_FOR_REF`, for the context manager only: how
    /// many hold the object behind `handle` strongly.
    pub fn strong_count(&self, proc: u64, handle: u32) -> Result<u32, i64> {
        let s = self.st();
        if s.mgr.is_none_or(|m| s.nodes[m].owner != proc) {
            return Err(EPERM);
        }
        let r = s.procs.get(&proc).and_then(|p| p.refs.get(&handle)).filter(|r| r.strong > 0).ok_or(EINVAL)?;
        Ok(s.nodes[r.node].strong)
    }

    /// `tid` enters a read (`blocked` false) or blocks in it for want of
    /// work: a blocked looper thread with nothing in progress is free to
    /// take the process's next call.
    pub fn set_waiting(&self, proc: u64, tid: u64, blocked: bool) {
        if let Some(p) = self.st().procs.get_mut(&proc) {
            let t = p.thread(tid);
            t.waiting = blocked && t.looper && t.stack.is_empty() && t.todo.is_empty();
        }
    }

    /// Whether `tid`, about to return from a read with work, should be told
    /// to start another pool thread (`BR_SPAWN_LOOPER`): no thread is left
    /// waiting, none is on its way, and the limit allows one. Without it
    /// two processes calling each other soon wait for each other forever.
    pub fn spawn_looper(&self, proc: u64, tid: u64) -> bool {
        let mut s = self.st();
        let Some(p) = s.procs.get_mut(&proc) else { return false };
        let spawn = p.requested == 0 && p.started < p.max_threads && p.thread(tid).looper && !p.threads.values().any(|t| t.waiting);
        p.requested += spawn as u32;
        spawn
    }

    /// The receive area, from `mmap`.
    pub fn set_buffer(&self, proc: u64, addr: u64, len: u64) -> Result<(), i64> {
        let mut s = self.st();
        let p = s.procs.get_mut(&proc).ok_or(EINVAL)?;
        if p.buf.is_some() {
            return Err(EBUSY);
        }
        p.buf = Some((addr, len.min(4 << 20)));
        Ok(())
    }

    pub fn set_context_mgr(&self, proc: u64, ptr: u64, cookie: u64, flags: u32) -> Result<(), i64> {
        let mut s = self.st();
        if s.mgr.is_some() {
            return Err(EBUSY);
        }
        let n = s.node_for(proc, ptr, cookie, flags);
        s.nodes[n].pinned = true;
        s.mgr = Some(n);
        Ok(())
    }

    pub fn thread_exit(&self, proc: u64, tid: u64) {
        let mut s = self.st();
        let Some(t) = s.procs.get_mut(&proc).and_then(|p| p.threads.remove(&tid)) else { return };
        // Calls it had not read yet, then those it was handling.
        let unread: Vec<ThreadId> = t.todo.iter().filter_map(|w| if let Work::Txn(t) = w { t.from } else { None }).collect();
        let handled = t.stack.iter().filter_map(|f| if let Frame::In(from, _) = f { Some(*from) } else { None });
        for from in unread.into_iter().chain(handled) {
            s.dead_reply(from);
        }
    }

    /// What `tid` is doing and has queued (diagnostics).
    pub fn describe(&self, proc: u64, tid: Option<u64>) -> String {
        let mut s = self.st();
        let Some(p) = s.procs.get_mut(&proc) else { return "released".into() };
        let queued = p.todo.len();
        let Some(t) = tid.and_then(|t| p.threads.get(&t)) else { return format!("process queue {queued}") };
        let stack: Vec<String> = t.stack.iter().map(|f| match f {
            Frame::Out => "out".into(),
            Frame::In(x, _) => format!("in from {}/{}", x.0, x.1),
        }).collect();
        format!("proc {proc} stack {stack:?} todo {} looper {} process queue {queued}", t.todo.len(), t.looper)
    }

    /// Is there work for `tid` (or, for `poll`, for the process)?
    pub fn has_work(&self, proc: u64, tid: Option<u64>) -> bool {
        let mut s = self.st();
        let Some(p) = s.procs.get_mut(&proc) else { return true }; // released: don't block
        match tid {
            None => !p.todo.is_empty(),
            Some(tid) => {
                let has_proc = !p.todo.is_empty();
                let t = p.thread(tid);
                !t.todo.is_empty() || (has_proc && t.stack.is_empty() && t.looper)
            }
        }
    }

    /// Execute one command from a `BINDER_WRITE_READ` write buffer.
    pub fn write(&self, proc: u64, tid: u64, cmd: u32, arg: &[u8], mem: &dyn Mem) -> Result<(), i64> {
        let mut s = self.st();
        if !s.procs.contains_key(&proc) {
            return Err(EINVAL);
        }
        let me = (proc, tid);
        if trace_tid(tid) {
            let flags = if arg.len() >= 24 { u32::from_le_bytes(arg[20..24].try_into().unwrap()) } else { 0 };
            let code = if arg.len() >= 20 { u32::from_le_bytes(arg[16..20].try_into().unwrap()) } else { 0 };
            let st: Vec<&str> = s.procs.get_mut(&proc).unwrap().thread(tid).stack.iter().map(|f| if matches!(f, Frame::Out) { "Out" } else { "In" }).collect();
            eprintln!("[binder {tid}] write cmd {cmd:#x} code {code:#x} flags {flags:#x} stack {st:?}");
        }
        let need = ((cmd >> 16) & 0x3fff) as usize;
        if arg.len() < need {
            return Err(EINVAL);
        }
        match cmd {
            bc::TRANSACTION | bc::REPLY | bc::TRANSACTION_SG | bc::REPLY_SG => {
                let sg = if matches!(cmd, bc::TRANSACTION_SG | bc::REPLY_SG) { u64_at(arg, 64) } else { 0 };
                s.transact(me, matches!(cmd, bc::REPLY | bc::REPLY_SG), &arg[..64], sg, mem);
            }
            bc::FREE_BUFFER => s.free_buffer(proc, u64_at(arg, 0)),
            bc::INCREFS | bc::ACQUIRE | bc::RELEASE | bc::DECREFS => {
                let (ds, dw) = match cmd {
                    bc::INCREFS => (0, 1),
                    bc::ACQUIRE => (1, 0),
                    bc::RELEASE => (-1, 0),
                    _ => (0, -1),
                };
                s.ref_change(proc, u32_at(arg, 0), ds, dw)?;
            }
            bc::INCREFS_DONE | bc::ACQUIRE_DONE => s.confirmed(proc, u64_at(arg, 0), u64_at(arg, 8), cmd == bc::ACQUIRE_DONE),
            bc::DEAD_BINDER_DONE => {}
            bc::REGISTER_LOOPER => {
                let p = s.procs.get_mut(&proc).unwrap();
                p.thread(tid).looper = true;
                if p.requested > 0 {
                    p.requested -= 1;
                    p.started += 1;
                }
            }
            bc::ENTER_LOOPER => s.procs.get_mut(&proc).unwrap().thread(tid).looper = true,
            bc::EXIT_LOOPER => s.procs.get_mut(&proc).unwrap().thread(tid).looper = false,
            bc::REQUEST_DEATH_NOTIFICATION | bc::CLEAR_DEATH_NOTIFICATION => {
                let (handle, cookie) = (u32_at(arg, 0), u64_at(arg, 4));
                let st = &mut *s;
                let p = st.procs.get_mut(&proc).unwrap();
                let Some(r) = p.refs.get_mut(&handle) else { return Ok(()) }; // (Linux logs and goes on)
                if cmd == bc::REQUEST_DEATH_NOTIFICATION {
                    r.death = Some(cookie);
                    if st.nodes[r.node].dead {
                        r.death = None;
                        p.todo.push_back(Work::DeadBinder(cookie));
                    }
                } else if r.death == Some(cookie) {
                    r.death = None;
                    p.thread(tid).todo.push_back(Work::ClearDeathDone(cookie));
                }
            }
            bc::REQUEST_FREEZE_NOTIFICATION | bc::CLEAR_FREEZE_NOTIFICATION => {
                let (handle, cookie) = (u32_at(arg, 0), u64_at(arg, 4));
                let st = &mut *s;
                let node = st.procs[&proc].refs.get(&handle).ok_or(EINVAL)?.node;
                let owner = &st.nodes[node];
                let frozen = if owner.dead { None } else { st.procs.get(&owner.owner).map(|o| o.frozen) };
                let p = st.procs.get_mut(&proc).unwrap();
                let r = p.refs.get_mut(&handle).unwrap();
                if cmd == bc::REQUEST_FREEZE_NOTIFICATION {
                    if r.freeze.is_some() {
                        return Err(EINVAL);
                    }
                    p.next_freeze += 1;
                    let id = p.next_freeze;
                    r.freeze = Some(id);
                    p.freezes.insert(id, Freeze { cookie, frozen: frozen.unwrap_or(false), cleared: false, queued: false, sent: false, resend: false });
                    if frozen.is_some() {
                        p.freeze_news(id); // (the state now)
                    }
                } else {
                    let id = r.freeze.filter(|id| p.freezes[id].cookie == cookie).ok_or(EINVAL)?;
                    r.freeze = None;
                    p.freezes.get_mut(&id).unwrap().cleared = true;
                    p.freeze_news(id);
                }
            }
            bc::FREEZE_NOTIFICATION_DONE => {
                let cookie = u64_at(arg, 0);
                let p = s.procs.get_mut(&proc).unwrap();
                let (&id, f) = p.freezes.iter_mut().find(|(_, f)| f.sent && f.cookie == cookie).ok_or(EINVAL)?;
                f.sent = false;
                if std::mem::take(&mut f.resend) {
                    p.freeze_news(id);
                }
            }
            _ => return Err(EINVAL),
        }
        Ok(())
    }

    /// The next return for `tid` that fits in `space` bytes.
    pub fn read(&self, proc: u64, tid: u64, space: usize) -> Option<Item> {
        self.read_in(proc, tid, space, &mut true)
    }

    /// One item of a read. As in Linux, whether the thread may take the
    /// process's work is decided once per read: `proc_ok` starts true and
    /// turns false once the read has taken the thread's own work (else a
    /// new call could follow a `BR_TRANSACTION_COMPLETE` that ends the
    /// caller's wait, and be left unhandled in its buffer).
    pub fn read_in(&self, proc: u64, tid: u64, space: usize, proc_ok: &mut bool) -> Option<Item> {
        let mut s = self.st();
        let p = s.procs.get_mut(&proc)?;
        let proc_work = *proc_ok && !p.todo.is_empty() && {
            let t = p.thread(tid);
            t.todo.is_empty() && t.stack.is_empty() && t.looper
        };
        if !proc_work {
            *proc_ok = false;
        }
        let queue = if proc_work { &mut p.todo } else { &mut p.thread(tid).todo };
        let size = match queue.front()? {
            Work::Txn(t) if t.secctx.is_some() => 4 + 72,
            Work::Txn(_) | Work::Reply(_) => 4 + 64,
            Work::NodeRef(..) | Work::Freeze(_) => 4 + 16,
            Work::DeadBinder(_) | Work::ClearDeathDone(_) => 4 + 8,
            _ => 4,
        };
        if size > space {
            return None;
        }
        let w = queue.pop_front().unwrap();
        if trace_tid(tid) {
            let what = match &w { Work::Txn(t) => format!("txn code {:#x} flags {:#x}", t.code, t.flags), Work::Reply(_) => "reply".into(), Work::Complete => "complete".into(), Work::DeadReply => "dead".into(), Work::FailedReply => "failed".into(), Work::FrozenReply => "frozen".into(), _ => "other".into() };
            eprintln!("[binder {tid}] read {what} (proc_work {proc_work})");
        }
        let mut head = Vec::with_capacity(size);
        let mut word = |v: u32| head.extend(v.to_le_bytes());
        let item = match w {
            Work::Complete | Work::PendingFrozen | Work::SpamSuspect => {
                word(match w {
                    Work::PendingFrozen => br::TRANSACTION_PENDING_FROZEN,
                    Work::SpamSuspect if p.spam_detection => br::ONEWAY_SPAM_SUSPECT,
                    _ => br::TRANSACTION_COMPLETE,
                });
                Item { head, mem: None, txn: false }
            }
            Work::FrozenReply => {
                word(br::FROZEN_REPLY);
                Item { head, mem: None, txn: true }
            }
            Work::Freeze(id) => {
                let f = p.freezes.get_mut(&id).unwrap();
                f.queued = false;
                word(if f.cleared { br::CLEAR_FREEZE_NOTIFICATION_DONE } else { br::FROZEN_BINDER });
                head.extend(f.cookie.to_le_bytes());
                let news = !f.cleared;
                if news {
                    // struct binder_frozen_state_info: cookie, is_frozen, reserved
                    head.extend((f.frozen as u64).to_le_bytes());
                    f.sent = true;
                } else {
                    p.freezes.remove(&id);
                }
                // (Its recipient may make calls: as for a death, below.)
                Item { head, mem: None, txn: news }
            }
            Work::DeadReply => {
                word(br::DEAD_REPLY);
                Item { head, mem: None, txn: true }
            }
            Work::FailedReply => {
                word(br::FAILED_REPLY);
                Item { head, mem: None, txn: true }
            }
            Work::NodeRef(cmd, ptr, cookie) => {
                word(cmd);
                head.extend(ptr.to_le_bytes());
                head.extend(cookie.to_le_bytes());
                Item { head, mem: None, txn: false }
            }
            Work::DeadBinder(c) | Work::ClearDeathDone(c) => {
                word(if matches!(w, Work::DeadBinder(_)) { br::DEAD_BINDER } else { br::CLEAR_DEATH_NOTIFICATION_DONE });
                head.extend(c.to_le_bytes());
                // A death ends the read, as on Linux: its recipient may make
                // calls. With a new call after it in the same buffer, the
                // thread would handle that inside its own call, and answer
                // or be answered for the wrong one (system_server once held
                // a lock forever, waiting for a reply it had already had).
                Item { head, mem: None, txn: matches!(w, Work::DeadBinder(_)) }
            }
            Work::Txn(t) | Work::Reply(t) => {
                let reply = t.target_ptr == u64::MAX;
                let cmd = if reply {
                    br::REPLY
                } else if t.secctx.is_some() {
                    br::TRANSACTION_SEC_CTX
                } else {
                    br::TRANSACTION
                };
                head.extend(cmd.to_le_bytes());
                if std::env::var_os("HF_BINDER_DEBUG").is_some() && !reply {
                    eprintln!("[binder] deliver code {:#x} ptr {:#x} cookie {:#x} size {} offs {}", t.code, t.target_ptr, t.cookie, t.data_size, t.offsets_size);
                }
                let mut d = [0u8; 64];
                if !reply {
                    put64(&mut d, 0, t.target_ptr);
                    put64(&mut d, 8, t.cookie);
                }
                put32(&mut d, 16, t.code);
                put32(&mut d, 20, t.flags);
                put32(&mut d, 24, t.sender_pid);
                put32(&mut d, 28, t.sender_euid);
                put64(&mut d, 32, t.data_size);
                put64(&mut d, 40, t.offsets_size);
                put64(&mut d, 48, t.addr);
                put64(&mut d, 56, t.addr + align8(t.data_size as usize) as u64);
                head.extend(d);
                if let Some(sc) = t.secctx {
                    head.extend(sc.to_le_bytes());
                }
                if let Some(from) = t.from {
                    let lift = t.lift.as_ref().map(|_| Lift::thread(tid));
                    p.thread(tid).stack.push(Frame::In(from, lift));
                }
                let t = *t;
                Item { head, mem: Some((t.addr, t.bytes, t.fds)), txn: true }
            }
        };
        Some(item)
    }
}

impl State {
    fn node_for(&mut self, owner: u64, ptr: u64, cookie: u64, flags: u32) -> NodeId {
        let p = self.procs.get_mut(&owner).unwrap();
        if let Some(&n) = p.nodes.get(&ptr) {
            // The same object, unless its cookie changed: then the old
            // object was freed and a new one reuses its address (the real
            // driver would have freed the old node). The new object gets
            // its own node, so reference commands carry its cookie.
            if self.nodes[n].cookie == cookie {
                return n;
            }
        }
        let n = self.nodes.len();
        if std::env::var_os("HF_BINDER_DEBUG").is_some() {
            eprintln!("[binder] node {n} of {owner}: ptr {ptr:#x} cookie {cookie:#x}");
        }
        self.nodes.push(Node {
            owner,
            ptr,
            cookie,
            flags,
            dead: false,
            pinned: false,
            weak: 0,
            strong: 0,
            told_weak: false,
            told_strong: false,
            pending_weak: false,
            pending_strong: false,
            one_way_busy: false,
            one_way: VecDeque::new(),
        });
        p.nodes.insert(ptr, n);
        n
    }

    /// The node behind `handle` in `proc` (0: the context manager).
    fn lookup(&self, proc: u64, handle: u32) -> Option<NodeId> {
        if handle == 0 {
            return self.mgr;
        }
        self.procs.get(&proc)?.refs.get(&handle).map(|r| r.node)
    }

    /// Tell a node's owner to take or drop its hold for remote refs.
    fn tell(&mut self, n: NodeId) {
        let node = &mut self.nodes[n];
        if node.dead || node.pinned {
            return;
        }
        let mut cmds = Vec::new();
        if node.weak > 0 && !node.told_weak {
            node.told_weak = true;
            node.pending_weak = true;
            cmds.push(br::INCREFS);
        }
        if node.strong > 0 && !node.told_strong {
            node.told_strong = true;
            node.pending_strong = true;
            cmds.push(br::ACQUIRE);
        }
        if node.strong == 0 && node.told_strong && !node.pending_strong {
            node.told_strong = false;
            cmds.push(br::RELEASE);
        }
        if node.weak == 0 && node.told_weak && !node.pending_weak && !node.told_strong {
            node.told_weak = false;
            cmds.push(br::DECREFS);
        }
        let (owner, ptr, cookie) = (node.owner, node.ptr, node.cookie);
        let to_thread = self.sending.filter(|t| t.0 == owner);
        if let Some(p) = self.procs.get_mut(&owner) {
            for c in cmds {
                let w = Work::NodeRef(c, ptr, cookie);
                match to_thread {
                    Some(t) => p.thread(t.1).todo.push_back(w),
                    None => p.todo.push_back(w),
                }
            }
        }
    }

    /// The owner took the hold it was told to take.
    fn confirmed(&mut self, owner: u64, ptr: u64, cookie: u64, strong: bool) {
        let known = self.procs.get(&owner).and_then(|p| p.nodes.get(&ptr).copied()).filter(|&n| self.nodes[n].cookie == cookie);
        // (An address reused by a newer object: look for the older one.)
        let Some(n) = known.or_else(|| self.nodes.iter().rposition(|n| (n.owner, n.ptr, n.cookie) == (owner, ptr, cookie))) else { return };
        if strong {
            self.nodes[n].pending_strong = false;
        } else {
            self.nodes[n].pending_weak = false;
        }
        self.tell(n);
    }

    /// `proc`'s handle for node `n`, created if needed.
    fn handle_for(&mut self, proc: u64, n: NodeId) -> Result<u32, i64> {
        let mgr = self.mgr;
        let p = self.procs.get_mut(&proc).ok_or(EINVAL)?;
        if let Some(&h) = p.by_node.get(&n) {
            return Ok(h);
        }
        let h = if Some(n) == mgr { 0 } else { (1..).find(|h| !p.refs.contains_key(h)).unwrap() };
        p.refs.insert(h, Ref { node: n, strong: 0, weak: 0, death: None, freeze: None });
        p.by_node.insert(n, h);
        self.nodes[n].weak += 1;
        Ok(h)
    }

    /// Adjust a ref's counts (handle 0 is created on demand).
    fn ref_change(&mut self, proc: u64, handle: u32, ds: i32, dw: i32) -> Result<(), i64> {
        if handle == 0 && (ds > 0 || dw > 0) {
            let n = self.mgr.ok_or(EINVAL)?;
            self.handle_for(proc, n)?;
        }
        let p = self.procs.get_mut(&proc).ok_or(EINVAL)?;
        let r = p.refs.get_mut(&handle).ok_or(EINVAL)?;
        let was_strong = r.strong > 0;
        let (s, w) = (r.strong as i64 + ds as i64, r.weak as i64 + dw as i64);
        if s < 0 || w < 0 {
            return Err(EINVAL);
        }
        (r.strong, r.weak) = (s as u32, w as u32);
        let (n, now_strong, gone) = (r.node, r.strong > 0, r.strong == 0 && r.weak == 0);
        if gone {
            let freeze = p.refs.remove(&handle).and_then(|r| r.freeze);
            p.by_node.remove(&n);
            p.drop_freeze(freeze);
        }
        let node = &mut self.nodes[n];
        if was_strong && !now_strong {
            node.strong -= 1;
        } else if !was_strong && now_strong {
            node.strong += 1;
        }
        if gone {
            node.weak -= 1;
        }
        self.tell(n);
        Ok(())
    }

    fn free_buffer(&mut self, proc: u64, addr: u64) {
        let Some(a) = self.procs.get_mut(&proc).and_then(|p| p.allocs.remove(&addr)) else { return };
        if let Some(n) = a.one_way {
            match self.nodes[n].one_way.pop_front() {
                Some(t) => self.procs.get_mut(&proc).unwrap().todo.push_back(Work::Txn(t)),
                None => self.nodes[n].one_way_busy = false,
            }
        }
        self.let_go(proc, a);
    }

    /// Drop what a buffer of `proc` held.
    fn let_go(&mut self, proc: u64, a: Alloc) {
        if let Some(n) = a.target {
            self.nodes[n].strong -= 1;
            self.nodes[n].weak -= 1;
            self.tell(n);
        }
        self.unhold(proc, a.held);
    }

    fn unhold(&mut self, proc: u64, held: Vec<(Held, bool)>) {
        for (h, strong) in held {
            match h {
                Held::Handle(h) => {
                    let _ = self.ref_change(proc, h, -(strong as i32), -(!strong as i32));
                }
                Held::Own(n) => {
                    self.nodes[n].strong -= strong as u32;
                    self.nodes[n].weak -= 1;
                    self.tell(n);
                }
            }
        }
    }

    /// Tell those who asked that binder process `id` is frozen, or not.
    fn tell_frozen(&mut self, id: u64, frozen: bool) {
        let nodes = &self.nodes;
        for q in self.procs.values_mut() {
            let ids: Vec<u64> = q.refs.values().filter(|r| nodes[r.node].owner == id && !nodes[r.node].dead).filter_map(|r| r.freeze).collect();
            for f in ids {
                q.freezes.get_mut(&f).unwrap().frozen = frozen;
                q.freeze_news(f);
            }
        }
    }

    /// See [`Ctx::busy`].
    fn busy(&self, id: u64) -> bool {
        let p = &self.procs[&id];
        let calls = |q: &Queue| q.iter().any(|w| matches!(w, Work::Txn(_)));
        calls(&p.todo) || p.threads.values().any(|t| !t.stack.is_empty() || calls(&t.todo)) || self.nodes.iter().any(|n| n.owner == id && !n.one_way.is_empty())
    }

    /// `me`'s call failed: it reads `w`, and may ask why.
    fn fail(&mut self, me: ThreadId, w: Work, why: i64) {
        let cmd = match w {
            Work::DeadReply => br::DEAD_REPLY,
            Work::FrozenReply => br::FROZEN_REPLY,
            _ => br::FAILED_REPLY,
        };
        let id = self.transactions;
        if let Some(p) = self.procs.get_mut(&me.0) {
            let t = p.thread(me.1);
            t.error = Some((id, cmd, -why as i32));
            t.todo.push_back(w);
        }
    }

    fn push_thread(&mut self, t: ThreadId, w: Work) -> bool {
        match self.procs.get_mut(&t.0) {
            Some(p) => {
                p.thread(t.1).todo.push_back(w);
                true
            }
            None => false,
        }
    }

    /// The call `t` was waiting on can't be answered.
    fn dead_reply(&mut self, t: ThreadId) {
        if let Some(th) = self.procs.get_mut(&t.0).and_then(|p| p.threads.get_mut(&t.1)) {
            if matches!(th.stack.last(), Some(Frame::Out)) {
                th.stack.pop();
            } else {
                eprintln!("[binder] dead reply to {:?}, which is not waiting", t);
            }
            th.todo.push_back(Work::DeadReply);
        }
    }

    /// `BC_TRANSACTION` / `BC_REPLY` (and their scatter-gather forms).
    fn transact(&mut self, me: ThreadId, reply: bool, tr: &[u8], sg_size: u64, mem: &dyn Mem) {
        let (handle, code, flags) = (u32_at(tr, 0), u32_at(tr, 16), u32_at(tr, 20));
        let (data_size, offsets_size, data_ptr, offsets_ptr) = (u64_at(tr, 32), u64_at(tr, 40), u64_at(tr, 48), u64_at(tr, 56));
        let one_way = !reply && flags & TF_ONE_WAY != 0;
        self.transactions = self.transactions.wrapping_add(1);
        self.procs.get_mut(&me.0).unwrap().thread(me.1).error = None;

        // Where it goes.
        let (to_proc, to_thread, node) = if reply {
            let th = self.procs.get_mut(&me.0).unwrap().thread(me.1);
            match th.stack.last() {
                Some(Frame::In(from, _)) => {
                    let from = *from;
                    th.stack.pop();
                    if !self.procs.get(&from.0).is_some_and(|p| p.threads.contains_key(&from.1)) {
                        self.fail(me, Work::DeadReply, 0);
                        return;
                    }
                    (from.0, Some(from), None)
                }
                _ => {
                    self.fail(me, Work::FailedReply, EPROTO);
                    return;
                }
            }
        } else {
            let Some(n) = self.lookup(me.0, handle) else {
                self.fail(me, if handle == 0 { Work::DeadReply } else { Work::FailedReply }, EINVAL);
                return;
            };
            if self.nodes[n].dead || !self.procs.contains_key(&self.nodes[n].owner) {
                self.fail(me, Work::DeadReply, EINVAL);
                return;
            }
            let owner = self.nodes[n].owner;
            let p = self.procs.get_mut(&owner).unwrap();
            if p.frozen {
                if !one_way {
                    p.sync_recv = true;
                    self.fail(me, Work::FrozenReply, ESRCH);
                    return;
                }
                p.async_recv = true;
            }
            // A call back into a process that is waiting on us goes to the
            // very thread that waits (so recursion doesn't deadlock).
            let th = if one_way {
                None
            } else {
                self.procs[&me.0].threads.get(&me.1).and_then(|t| {
                    t.stack.iter().rev().find_map(|f| match f {
                        Frame::In(from, _) if from.0 == owner => Some(*from),
                        _ => None,
                    })
                })
            };
            (owner, th, Some(n))
        };

        match self.build(me, to_proc, node, code, flags, (data_size, offsets_size, data_ptr, offsets_ptr), sg_size, reply, mem) {
            Ok(mut t) => {
                t.from = (!reply && !one_way).then_some(me);
                if reply {
                    t.target_ptr = u64::MAX; // (marks a reply)
                    let to = to_thread.unwrap();
                    if let Some(th) = self.procs.get_mut(&to.0).and_then(|p| p.threads.get_mut(&to.1)) {
                        if matches!(th.stack.last(), Some(Frame::Out)) {
                            th.stack.pop();
                        } else {
                            let st: Vec<String> = th.stack.iter().map(|f| match f { Frame::Out => "Out".into(), Frame::In(x, _) => format!("In({},{})", x.0, x.1) }).collect();
                            eprintln!("[binder] stray reply from {:?} to {:?}: its stack {:?}, todo {}", me, to, st, th.todo.len());
                        }
                    } else {
                        eprintln!("[binder] reply from {:?} to gone thread {:?}", me, to);
                    }
                    self.push_thread(to, Work::Reply(Box::new(t)));
                    self.push_thread(me, Work::Complete);
                    return;
                }
                let n = node.unwrap();
                self.procs.get_mut(&to_proc).unwrap().allocs.get_mut(&t.addr).unwrap().target = Some(n);
                self.nodes[n].strong += 1;
                self.nodes[n].weak += 1;
                self.tell(n);
                let mut done = Work::Complete;
                if one_way {
                    let p = self.procs.get_mut(&to_proc).unwrap();
                    let a = p.allocs.get_mut(&t.addr).unwrap();
                    a.one_way = Some(n);
                    a.async_from = Some(me.0);
                    if p.spam_suspect(me.0) {
                        done = Work::SpamSuspect;
                    }
                    if p.frozen {
                        done = Work::PendingFrozen;
                    }
                    if std::mem::replace(&mut self.nodes[n].one_way_busy, true) {
                        let q = &mut self.nodes[n].one_way;
                        // An update replaces the last such call still waiting.
                        let old = if p.frozen && flags & TF_UPDATE_TXN != 0 {
                            q.iter().position(|o| (o.sender, o.code, o.flags) == (t.sender, t.code, t.flags)).and_then(|i| q.remove(i))
                        } else {
                            None
                        };
                        q.push_back(Box::new(t));
                        if let Some(a) = old.and_then(|o| p.allocs.remove(&o.addr)) {
                            self.let_go(to_proc, a);
                        }
                    } else {
                        p.todo.push_back(Work::Txn(Box::new(t)));
                    }
                } else {
                    let p = self.procs.get_mut(&to_proc).unwrap();
                    t.lift = crate::waits::front().then(|| to_thread.map_or_else(|| Lift::process(p.pid), |to| Lift::thread(to.1)));
                    match to_thread {
                        Some(to) => p.thread(to.1).todo.push_back(Work::Txn(Box::new(t))),
                        None => p.todo.push_back(Work::Txn(Box::new(t))),
                    }
                    self.procs.get_mut(&me.0).unwrap().thread(me.1).stack.push(Frame::Out);
                }
                self.push_thread(me, done);
            }
            Err(e) => {
                if reply {
                    // The caller still needs an answer.
                    self.fail(to_thread.unwrap(), Work::FailedReply, e);
                    if let Some(th) = self.procs.get_mut(&to_thread.unwrap().0).and_then(|p| p.threads.get_mut(&to_thread.unwrap().1)) {
                        if matches!(th.stack.last(), Some(Frame::Out)) {
                            th.stack.pop();
                        }
                    }
                }
                self.fail(me, Work::FailedReply, e);
            }
        }
    }

    /// Copy a transaction into a new buffer of `to`'s, translating objects.
    #[allow(clippy::too_many_arguments)]
    fn build(
        &mut self,
        me: ThreadId,
        to: u64,
        node: Option<NodeId>,
        code: u32,
        flags: u32,
        (data_size, offsets_size, data_ptr, offsets_ptr): (u64, u64, u64, u64),
        sg_size: u64,
        reply: bool,
        mem: &dyn Mem,
    ) -> Result<Txn, i64> {
        if data_size > 1 << 22 || offsets_size > 1 << 20 || sg_size > 1 << 22 {
            return Err(ENOSPC); // (libbinder aborts on what EINVAL says is its own mistake)
        }
        if offsets_size % 8 != 0 {
            return Err(EINVAL);
        }
        let data = mem.read(data_ptr, data_size)?;
        let offs = mem.read(offsets_ptr, offsets_size)?;
        let ds = data_size as usize;
        let off_at = align8(ds);
        let sg_at = off_at + offsets_size as usize;
        let want_sec = !reply && node.is_some_and(|n| self.nodes[n].flags & FLAT_BINDER_FLAG_TXN_SECURITY_CTX != 0);
        let sec_at = sg_at + align8(sg_size as usize);
        let total = sec_at + if want_sec { SECCTX.len() } else { 0 };
        let addr = self.procs.get_mut(&to).ok_or(EINVAL)?.alloc(total as u64).ok_or(ENOSPC)?;

        let mut bytes = vec![0u8; total];
        bytes[..ds].copy_from_slice(&data);
        bytes[off_at..sg_at].copy_from_slice(&offs);
        if want_sec {
            bytes[sec_at..].copy_from_slice(SECCTX);
        }
        let mut held: Vec<(Held, bool)> = Vec::new();
        let mut fds = Vec::new();
        self.sending = Some(me);
        let r = self.translate(me.0, to, addr, &mut bytes, ds, (off_at, sg_at), sg_size as usize, mem, &mut held, &mut fds);
        self.sending = None;
        if let Err(e) = r {
            self.unhold(to, held);
            self.procs.get_mut(&to).unwrap().allocs.remove(&addr);
            return Err(e);
        }
        let p = self.procs.get_mut(&to).unwrap();
        p.allocs.get_mut(&addr).unwrap().held = held;
        let sender_pid = if reply || flags & TF_ONE_WAY != 0 { 0 } else { self.procs[&me.0].pid as u32 };
        // The sender's uid goes with every transaction and reply (services
        // check Binder.getCallingUid()).
        let sender_euid = self.procs[&me.0].euid;
        let (target_ptr, cookie) = node.map_or((0, 0), |n| (self.nodes[n].ptr, self.nodes[n].cookie));
        Ok(Txn {
            from: None,
            sender: me.0,
            target_ptr,
            cookie,
            code,
            flags,
            sender_pid,
            sender_euid,
            addr,
            bytes,
            data_size,
            offsets_size,
            fds,
            secctx: want_sec.then_some(addr + sec_at as u64),
            lift: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn translate(
        &mut self,
        from: u64,
        to: u64,
        addr: u64,
        b: &mut [u8],
        ds: usize,
        (off_at, sg_at): (usize, usize),
        sg_size: usize,
        mem: &dyn Mem,
        held: &mut Vec<(Held, bool)>,
        fds: &mut Vec<(usize, Fd)>,
    ) -> Result<(), i64> {
        let n_obj = (sg_at - off_at) / 8;
        let mut sg_used = 0usize;
        // Placement of each PTR object's copy (for children and fd arrays).
        let mut placed: Vec<Option<(usize, usize)>> = vec![None; n_obj];
        let mut min_off = 0usize;
        for i in 0..n_obj {
            let o = u64_at(b, off_at + i * 8) as usize;
            if !o.is_multiple_of(4) || o < min_off || o + 4 > ds {
                return Err(EINVAL);
            }
            let ty = u32_at(b, o);
            let size = match ty {
                T_PTR => 40,
                T_FDA => 32,
                _ => 24,
            };
            if o + size > ds {
                return Err(EINVAL);
            }
            min_off = o + size;
            match ty {
                T_BINDER | T_WEAK_BINDER => {
                    let strong = ty == T_BINDER;
                    let n = self.node_for(from, u64_at(b, o + 8), u64_at(b, o + 16), u32_at(b, o + 4));
                    if self.nodes[n].owner != to {
                        let h = self.handle_for(to, n)?;
                        self.ref_change(to, h, strong as i32, !strong as i32)?;
                        held.push((Held::Handle(h), strong));
                        put32(b, o, if strong { T_HANDLE } else { T_WEAK_HANDLE });
                        put64(b, o + 8, h as u64);
                        put64(b, o + 16, 0);
                    }
                }
                T_HANDLE | T_WEAK_HANDLE => {
                    let strong = ty == T_HANDLE;
                    let n = self.lookup(from, u32_at(b, o + 8)).ok_or(EINVAL)?;
                    if self.nodes[n].owner == to {
                        // Back home: the object itself.
                        put32(b, o, if strong { T_BINDER } else { T_WEAK_BINDER });
                        put64(b, o + 8, self.nodes[n].ptr);
                        put64(b, o + 16, self.nodes[n].cookie);
                        self.nodes[n].strong += strong as u32;
                        self.nodes[n].weak += 1;
                        self.tell(n);
                        held.push((Held::Own(n), strong));
                    } else {
                        let h = self.handle_for(to, n)?;
                        self.ref_change(to, h, strong as i32, !strong as i32)?;
                        held.push((Held::Handle(h), strong));
                        put64(b, o + 8, h as u64);
                    }
                }
                T_FD => fds.push((o + 8, mem.share(u32_at(b, o + 8) as i32 as i64)?)),
                T_PTR => {
                    let (flags, buf, len) = (u32_at(b, o + 4), u64_at(b, o + 8), u64_at(b, o + 16) as usize);
                    if len > sg_size - sg_used {
                        return Err(EINVAL);
                    }
                    let at = sg_at + sg_used;
                    b[at..at + len].copy_from_slice(&mem.read(buf, len as u64)?);
                    put64(b, o + 8, addr + at as u64);
                    if flags & BINDER_BUFFER_FLAG_HAS_PARENT != 0 {
                        let (parent, poff) = (u64_at(b, o + 24) as usize, u64_at(b, o + 32) as usize);
                        let (pat, plen) = placed.get(parent).copied().flatten().ok_or(EINVAL)?;
                        if poff + 8 > plen {
                            return Err(EINVAL);
                        }
                        put64(b, pat + poff, addr + at as u64);
                    }
                    placed[i] = Some((at, len));
                    sg_used += align8(len);
                }
                T_FDA => {
                    let (num, parent, poff) = (u64_at(b, o + 8) as usize, u64_at(b, o + 16) as usize, u64_at(b, o + 24) as usize);
                    let (pat, plen) = placed.get(parent).copied().flatten().ok_or(EINVAL)?;
                    if num > 1024 || poff + 4 * num > plen {
                        return Err(EINVAL);
                    }
                    if std::env::var_os("HF_BINDER_DEBUG").is_some() {
                        let hdr: Vec<u32> = (0..3).map(|k| if pat + 4 * k + 4 <= b.len() { u32_at(b, pat + 4 * k) } else { 0 }).collect();
                        let ints: Vec<String> = (0..12).map(|k| format!("{:#x}", if pat + 4 * k + 4 <= b.len() { u32_at(b, pat + 4 * k) } else { 0 })).collect();
                        eprintln!("[binder] fda {from}->{to}: num {num} parent {parent} off {poff} parent len {plen} header {hdr:?} words {}", ints.join(" "));
                    }
                    for k in 0..num {
                        let at = pat + poff + 4 * k;
                        fds.push((at, mem.share(u32_at(b, at) as i32 as i64)?));
                    }
                }
                _ => return Err(EINVAL),
            }
        }
        Ok(())
    }

    /// A binder process is gone: its nodes die, callers waiting on it get
    /// `BR_DEAD_REPLY`, death notifications go out, its refs are dropped.
    fn release(&mut self, id: u64) {
        let Some(mut p) = self.procs.remove(&id) else { return };
        if self.mgr.is_some_and(|m| self.nodes[m].owner == id) {
            self.mgr = None;
        }
        for n in self.nodes.iter_mut().filter(|n| n.owner == id) {
            n.dead = true;
            n.one_way.clear();
        }
        for q in self.procs.values_mut() {
            for r in q.refs.values_mut() {
                if self.nodes[r.node].dead {
                    if let Some(c) = r.death.take() {
                        q.todo.push_back(Work::DeadBinder(c));
                    }
                }
            }
        }
        let mut waiting = Vec::new();
        crate::waits::changed(key(id));
        for w in p.todo.drain(..).chain(p.threads.values_mut().flat_map(|t| t.todo.drain(..))) {
            if let Work::Txn(t) = w {
                waiting.extend(t.from);
            }
        }
        for t in p.threads.values() {
            for f in &t.stack {
                if let Frame::In(from, _) = f {
                    waiting.push(*from);
                }
            }
        }
        for t in waiting {
            self.dead_reply(t);
        }
        for r in p.refs.values() {
            let node = &mut self.nodes[r.node];
            node.weak -= 1;
            if r.strong > 0 {
                node.strong -= 1;
            }
            let n = r.node;
            self.tell(n);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guest memory for unit tests: a flat byte array at address 0.
    struct Flat(Vec<u8>);
    impl Mem for Flat {
        fn read(&self, addr: u64, len: u64) -> Result<Vec<u8>, i64> {
            self.0.get(addr as usize..(addr + len) as usize).map(<[u8]>::to_vec).ok_or(EFAULT)
        }
        fn share(&self, _fd: i64) -> Result<Fd, i64> {
            Err(EBADF)
        }
    }

    fn txn(handle: u32, code: u32, flags: u32, data: (u64, u64), offs: (u64, u64)) -> Vec<u8> {
        let mut t = vec![0u8; 64];
        put32(&mut t, 0, handle);
        put32(&mut t, 16, code);
        put32(&mut t, 20, flags);
        put64(&mut t, 32, data.1);
        put64(&mut t, 40, offs.1);
        put64(&mut t, 48, data.0);
        put64(&mut t, 56, offs.0);
        t
    }

    fn cmds(ctx: &Ctx, proc: u64, tid: u64) -> Vec<u32> {
        let mut v = Vec::new();
        while let Some(i) = ctx.read(proc, tid, 1024) {
            v.push(u32_at(&i.head, 0));
        }
        v
    }

    #[test]
    fn asks_for_pool_threads_when_none_is_free() {
        let hub = Hub::default();
        let f = open(&hub, "/dev/binder").unwrap();
        let (ctx, p, none) = (f.ctx.clone(), f.proc, Flat(vec![]));
        ctx.write(p, 1, bc::ENTER_LOOPER, &[], &none).unwrap();
        assert!(!ctx.spawn_looper(p, 1), "no limit set: no pool");
        ctx.set_max_threads(p, 2);
        assert!(!ctx.spawn_looper(p, 9), "only a looper thread is asked");
        assert!(ctx.spawn_looper(p, 1));
        assert!(!ctx.spawn_looper(p, 1), "one at a time");
        ctx.write(p, 2, bc::REGISTER_LOOPER, &[], &none).unwrap();
        ctx.set_waiting(p, 2, true);
        assert!(!ctx.spawn_looper(p, 1), "thread 2 is free");
        ctx.set_waiting(p, 2, false);
        assert!(ctx.spawn_looper(p, 1));
        ctx.write(p, 3, bc::REGISTER_LOOPER, &[], &none).unwrap();
        assert!(!ctx.spawn_looper(p, 1), "the limit is reached");
    }

    #[test]
    fn one_way_calls_to_an_object_stay_in_order() {
        let hub = Hub::default();
        let (sm, client) = (open(&hub, "/dev/binder").unwrap(), open(&hub, "/dev/binder").unwrap());
        let (ctx, none) = (sm.ctx.clone(), Flat(vec![0; 64]));
        ctx.set_buffer(sm.proc, 0x10000, 0x10000).unwrap();
        ctx.set_context_mgr(sm.proc, 0, 0, 0).unwrap();
        for t in [1, 2] {
            ctx.write(sm.proc, t, bc::ENTER_LOOPER, &[], &none).unwrap();
        }
        for code in [7, 8, 9] {
            ctx.write(client.proc, 5, bc::TRANSACTION, &txn(0, code, TF_ONE_WAY, (0, 4), (0, 0)), &none).unwrap();
        }
        // While thread 1 handles the first, thread 2 gets none of the rest.
        for (code, thread, other) in [(7, 1, 2), (8, 2, 1), (9, 1, 2)] {
            let i = ctx.read(sm.proc, thread, 1024).unwrap();
            assert_eq!(u32_at(&i.head, 4 + 16), code);
            assert!(ctx.read(sm.proc, other, 1024).is_none());
            // A two-way call isn't held up by them.
            ctx.write(client.proc, 6, bc::TRANSACTION, &txn(0, 1, 0, (0, 4), (0, 0)), &none).unwrap();
            let c = ctx.read(sm.proc, other, 1024).unwrap();
            assert_eq!(u32_at(&c.head, 4 + 16), 1);
            ctx.write(sm.proc, other, bc::REPLY, &txn(0, 0, 0, (0, 0), (0, 0)), &none).unwrap();
            cmds(&ctx, sm.proc, other);
            cmds(&ctx, client.proc, 6);
            ctx.write(sm.proc, thread, bc::FREE_BUFFER, &i.mem.unwrap().0.to_le_bytes(), &none).unwrap();
        }
        assert!(ctx.read(sm.proc, 1, 1024).is_none());
    }

    /// An object is let go of only after the hold on it was confirmed, and
    /// not while a call to it is being handled.
    #[test]
    fn objects_outlive_calls_and_unconfirmed_holds() {
        let hub = Hub::default();
        let (sm, client) = (open(&hub, "/dev/binder").unwrap(), open(&hub, "/dev/binder").unwrap());
        let ctx = sm.ctx.clone();
        ctx.set_buffer(sm.proc, 0x10000, 0x10000).unwrap();
        ctx.set_buffer(client.proc, 0x20000, 0x10000).unwrap();
        ctx.set_context_mgr(sm.proc, 0, 0, 0).unwrap();
        let mut m = vec![0u8; 256];
        put32(&mut m, 0, T_BINDER);
        put64(&mut m, 8, 0xb0);
        put64(&mut m, 16, 0xc0);
        let mem = Flat(m);
        ctx.write(sm.proc, 1, bc::ENTER_LOOPER, &[], &mem).unwrap();
        ctx.write(client.proc, 3, bc::ENTER_LOOPER, &[], &mem).unwrap();
        let free = |p: u64, t: u64, i: Item| ctx.write(p, t, bc::FREE_BUFFER, &i.mem.unwrap().0.to_le_bytes(), &mem).unwrap();
        // The client sends its object; the receiver drops it at once.
        ctx.write(client.proc, 2, bc::TRANSACTION, &txn(0, 7, TF_ONE_WAY, (0, 24), (100, 8)), &mem).unwrap();
        assert_eq!(cmds(&ctx, client.proc, 2), [br::INCREFS, br::ACQUIRE, br::TRANSACTION_COMPLETE]);
        let i = ctx.read(sm.proc, 1, 1024).unwrap();
        // (It calls the object first, one way, then lets go of it.)
        ctx.write(sm.proc, 1, bc::TRANSACTION, &txn(1, 9, TF_ONE_WAY, (0, 4), (0, 0)), &mem).unwrap();
        free(sm.proc, 1, i);
        let call = ctx.read(client.proc, 3, 1024).unwrap();
        assert_eq!(u32_at(&call.head, 0), br::TRANSACTION);
        let mut who = 0xb0u64.to_le_bytes().to_vec();
        who.extend(0xc0u64.to_le_bytes());
        assert!(cmds(&ctx, client.proc, 3).is_empty(), "a call is being handled");
        free(client.proc, 3, call);
        assert!(cmds(&ctx, client.proc, 3).is_empty(), "the holds aren't confirmed");
        ctx.write(client.proc, 2, bc::INCREFS_DONE, &who, &mem).unwrap();
        assert!(cmds(&ctx, client.proc, 3).is_empty(), "the strong hold isn't confirmed");
        ctx.write(client.proc, 2, bc::ACQUIRE_DONE, &who, &mem).unwrap();
        assert_eq!(cmds(&ctx, client.proc, 3), [br::RELEASE, br::DECREFS]);
    }

    /// An object sent back to its owner stays until the owner has seen it,
    /// though the sender lets go of it at once.
    #[test]
    fn objects_that_come_home_are_held() {
        let (_hub, sm, client) = pair();
        let ctx = sm.ctx.clone();
        let mut m = vec![0u8; 256];
        put32(&mut m, 0, T_BINDER);
        put64(&mut m, 8, 0xb0);
        put64(&mut m, 16, 0xc0);
        put32(&mut m, 128, T_HANDLE);
        put64(&mut m, 136, 1);
        let mem = Flat(m);
        let free = |p: u64, t: u64, i: Item| ctx.write(p, t, bc::FREE_BUFFER, &i.mem.unwrap().0.to_le_bytes(), &mem).unwrap();
        ctx.write(client.proc, 2, bc::TRANSACTION, &txn(0, 7, 0, (0, 24), (100, 8)), &mem).unwrap();
        cmds(&ctx, client.proc, 2);
        let who: Vec<u8> = [0xb0u64, 0xc0].iter().flat_map(|v| v.to_le_bytes()).collect();
        ctx.write(client.proc, 2, bc::INCREFS_DONE, &who, &mem).unwrap();
        ctx.write(client.proc, 2, bc::ACQUIRE_DONE, &who, &mem).unwrap();
        let i = ctx.read(sm.proc, 1, 1024).unwrap();
        ctx.write(sm.proc, 1, bc::REPLY, &txn(0, 0, 0, (128, 24), (100, 8)), &mem).unwrap();
        free(sm.proc, 1, i);
        assert!(cmds(&ctx, client.proc, 1).is_empty(), "the reply holds it");
        let reply = ctx.read(client.proc, 2, 1024).unwrap();
        assert_eq!(u32_at(&reply.head, 0), br::REPLY);
        free(client.proc, 2, reply);
        assert_eq!(cmds(&ctx, client.proc, 1), [br::RELEASE, br::DECREFS]);
    }

    #[test]
    fn a_thread_that_exits_fails_the_calls_it_never_read() {
        let hub = Hub::default();
        let (sm, client) = (open(&hub, "/dev/binder").unwrap(), open(&hub, "/dev/binder").unwrap());
        let ctx = sm.ctx.clone();
        ctx.set_buffer(sm.proc, 0x10000, 0x10000).unwrap();
        ctx.set_buffer(client.proc, 0x20000, 0x10000).unwrap();
        ctx.set_context_mgr(sm.proc, 0, 0, 0).unwrap();
        let mut m = vec![0u8; 256];
        put32(&mut m, 0, T_BINDER);
        put64(&mut m, 8, 0xb0);
        let mem = Flat(m);
        ctx.write(sm.proc, 1, bc::ENTER_LOOPER, &[], &mem).unwrap();
        // Client thread 2 calls; while it waits it is called back, and exits.
        ctx.write(client.proc, 2, bc::TRANSACTION, &txn(0, 7, 0, (0, 24), (100, 8)), &mem).unwrap();
        assert!(ctx.read(sm.proc, 1, 1024).is_some());
        ctx.write(sm.proc, 1, bc::TRANSACTION, &txn(1, 9, 0, (0, 4), (0, 0)), &Flat(vec![0; 64])).unwrap();
        assert_eq!(cmds(&ctx, sm.proc, 1), [br::TRANSACTION_COMPLETE]);
        ctx.thread_exit(client.proc, 2);
        assert_eq!(cmds(&ctx, sm.proc, 1), [br::DEAD_REPLY]);
    }

    /// A context manager and a client on one device, both with a looper
    /// thread 1; pids 10 and 20.
    fn pair() -> (Hub, Rc<BinderFile>, Rc<BinderFile>) {
        let hub = Hub::default();
        let (sm, client) = (open(&hub, "/dev/binder").unwrap(), open(&hub, "/dev/binder").unwrap());
        sm.ctx.set_buffer(sm.proc, 0x10000, 0x10000).unwrap();
        sm.ctx.set_buffer(client.proc, 0x20000, 0x10000).unwrap();
        sm.ctx.set_context_mgr(sm.proc, 0, 0, 0).unwrap();
        sm.ctx.set_pid(sm.proc, 10, 1000);
        sm.ctx.set_pid(client.proc, 20, 1000);
        for p in [sm.proc, client.proc] {
            sm.ctx.write(p, 1, bc::ENTER_LOOPER, &[], &Flat(vec![])).unwrap();
        }
        (hub, sm, client)
    }

    #[test]
    fn calls_to_a_frozen_process() {
        let (_hub, sm, client) = pair();
        let (ctx, mem) = (sm.ctx.clone(), Flat(vec![0; 64]));
        let call = |code, flags| ctx.write(client.proc, 2, bc::TRANSACTION, &txn(0, code, flags, (0, 4), (0, 0)), &mem).unwrap();
        assert!(!ctx.freeze(99), "no such process");
        assert_eq!(ctx.frozen_info(99), None);
        // A call not replied to yet stands in the way.
        call(1, 0);
        assert!(ctx.freeze(10) && ctx.busy(10));
        assert_eq!(ctx.frozen_info(10), Some((2, 0)));
        ctx.freeze_failed(10);
        let i = ctx.read(sm.proc, 1, 1024).unwrap();
        assert!(ctx.busy(10) && ctx.busy(20), "being handled, and waited for");
        ctx.write(sm.proc, 1, bc::FREE_BUFFER, &i.mem.unwrap().0.to_le_bytes(), &mem).unwrap();
        ctx.write(sm.proc, 1, bc::REPLY, &txn(0, 0, 0, (0, 0), (0, 0)), &mem).unwrap();
        assert!(!ctx.busy(10));
        cmds(&ctx, sm.proc, 1);
        cmds(&ctx, client.proc, 2);

        assert!(ctx.freeze(10) && ctx.frozen(10, true));
        assert_eq!(ctx.frozen_info(10), Some((0, 0)));
        call(2, 0);
        assert_eq!(cmds(&ctx, client.proc, 2), [br::FROZEN_REPLY]);
        assert_eq!(ctx.take_error(client.proc, 2).1, br::FROZEN_REPLY);
        assert_eq!(ctx.take_error(client.proc, 2), (0, br::OK, 0), "told once");
        for (code, flags) in [(3, 0), (4, TF_UPDATE_TXN), (5, 0), (4, TF_UPDATE_TXN)] {
            call(code, TF_ONE_WAY | flags);
            assert_eq!(cmds(&ctx, client.proc, 2), [br::TRANSACTION_PENDING_FROZEN]);
        }
        assert_eq!(ctx.frozen_info(10), Some((1 | 2, 1)));
        // Thawed: the waiting calls, with only the later update.
        assert!(ctx.frozen(10, false));
        let mut codes = Vec::new();
        while let Some(i) = ctx.read(sm.proc, 1, 1024) {
            codes.push(u32_at(&i.head, 4 + 16));
            ctx.write(sm.proc, 1, bc::FREE_BUFFER, &i.mem.unwrap().0.to_le_bytes(), &mem).unwrap();
        }
        assert_eq!(codes, [3, 5, 4]);
        assert!(ctx.st().procs[&sm.proc].allocs.is_empty());
        assert_eq!(ctx.frozen_info(10), Some((0, 0)));
    }

    #[test]
    fn a_call_carries_its_callers_priority() {
        let (_hub, sm, client) = pair();
        let ctx = &sm.ctx;
        let none = Flat(vec![0; 8]);
        let lifted = |tid| crate::waits::lifted(10, tid);
        let call = |flags| ctx.write(client.proc, 1, bc::TRANSACTION, &txn(0, 7, flags, (0, 4), (0, 0)), &none).unwrap();
        crate::waits::set_front(true);
        call(TF_ONE_WAY);
        assert!(!lifted(1), "nobody waits for a one-way call");
        ctx.read(sm.proc, 1, 1024).unwrap();
        call(0);
        assert!(lifted(1) && lifted(5), "any thread may take it");
        ctx.read(sm.proc, 1, 1024).unwrap();
        while ctx.read(sm.proc, 1, 1024).is_some() {}
        assert!(lifted(1) && !lifted(5), "the one that did has it");
        ctx.write(sm.proc, 1, bc::REPLY, &txn(0, 0, 0, (0, 4), (0, 0)), &none).unwrap();
        assert!(!lifted(1), "until it has answered");
        cmds(ctx, client.proc, 1);
        crate::waits::set_front(false);
        call(0);
        assert!(!lifted(1), "a background caller's call stays that");
        cmds(ctx, sm.proc, 1);
        ctx.write(sm.proc, 1, bc::REPLY, &txn(0, 0, 0, (0, 4), (0, 0)), &none).unwrap();
        cmds(ctx, client.proc, 1);
        crate::waits::set_front(true);
        call(0);
        assert!(lifted(1));
        crate::waits::set_front(false);
        let (hub, ctx) = (_hub, sm.ctx.clone());
        drop((hub, sm));
        assert!(!crate::waits::lifted(10, 1), "nor does it outlive the process");
        drop(ctx);
    }

    #[test]
    fn freeze_notifications() {
        let (_hub, sm, client) = pair();
        let ctx = sm.ctx.clone();
        let mut m = vec![0u8; 256];
        put32(&mut m, 0, T_BINDER);
        put64(&mut m, 8, 0xb0);
        let mem = Flat(m);
        ctx.write(client.proc, 2, bc::TRANSACTION, &txn(0, 7, TF_ONE_WAY, (0, 24), (100, 8)), &mem).unwrap();
        ctx.read(sm.proc, 1, 1024).unwrap(); // (its handle 1)
        let ask = |cmd, cookie: u64| {
            let mut d = 1u32.to_le_bytes().to_vec();
            d.extend(cookie.to_le_bytes());
            ctx.write(sm.proc, 1, cmd, &d, &mem)
        };
        let next = || ctx.read(sm.proc, 1, 1024).map(|i| (u32_at(&i.head, 0), u64_at(&i.head, 4), i.head.get(12).copied()));
        let done = || ctx.write(sm.proc, 1, bc::FREEZE_NOTIFICATION_DONE, &5u64.to_le_bytes(), &mem);
        assert!(done().is_err());
        ask(bc::REQUEST_FREEZE_NOTIFICATION, 5).unwrap();
        assert!(ask(bc::REQUEST_FREEZE_NOTIFICATION, 5).is_err(), "one per handle");
        assert_eq!(next(), Some((br::FROZEN_BINDER, 5, Some(0))), "the state now");
        // Until it is acknowledged, only the latest news waits.
        ctx.frozen(20, true);
        ctx.frozen(20, false);
        ctx.frozen(20, true);
        assert_eq!(next(), None);
        done().unwrap();
        assert_eq!(next(), Some((br::FROZEN_BINDER, 5, Some(1))));
        assert!(ask(bc::CLEAR_FREEZE_NOTIFICATION, 6).is_err());
        ask(bc::CLEAR_FREEZE_NOTIFICATION, 5).unwrap();
        assert_eq!(next(), None);
        done().unwrap();
        assert_eq!(next(), Some((br::CLEAR_FREEZE_NOTIFICATION_DONE, 5, None)));
        // A handle let go of takes its notice along.
        ask(bc::REQUEST_FREEZE_NOTIFICATION, 7).unwrap();
        ctx.write(sm.proc, 1, bc::FREE_BUFFER, &0x10000u64.to_le_bytes(), &mem).unwrap();
        assert_eq!(next(), None);
    }

    #[test]
    fn a_sender_that_fills_the_buffer_is_told() {
        let (_hub, sm, client) = pair();
        let (ctx, mem) = (sm.ctx.clone(), Flat(vec![0; 0x1000]));
        ctx.set_spam_detection(client.proc, true);
        let mut got = Vec::new();
        for _ in 0..8 {
            ctx.write(client.proc, 2, bc::TRANSACTION, &txn(0, 7, TF_ONE_WAY, (0, 0x1000), (0, 0)), &mem).unwrap();
            got.extend(cmds(&ctx, client.proc, 2));
        }
        // 64 KiB: over 80% of the one-way half is used from the 7th on.
        let mut want = [br::TRANSACTION_COMPLETE; 8];
        want[6] = br::ONEWAY_SPAM_SUSPECT;
        assert_eq!(got, want);
    }

    #[test]
    fn who_holds_an_object() {
        let (_hub, sm, client) = pair();
        let ctx = sm.ctx.clone();
        let mut m = vec![0u8; 256];
        put32(&mut m, 0, T_BINDER);
        put64(&mut m, 8, 0xb0);
        put64(&mut m, 16, 0xc0);
        let mem = Flat(m);
        ctx.write(client.proc, 2, bc::TRANSACTION, &txn(0, 7, TF_ONE_WAY, (0, 24), (100, 8)), &mem).unwrap();
        ctx.read(sm.proc, 1, 1024).unwrap();
        assert_eq!(ctx.strong_count(sm.proc, 1), Ok(1));
        assert_eq!(ctx.strong_count(sm.proc, 2), Err(EINVAL));
        assert_eq!(ctx.strong_count(client.proc, 1), Err(EPERM));
        assert_eq!(ctx.next_node(client.proc, 0), Some((0xb0, 0xc0, true, true)));
        assert_eq!(ctx.next_node(client.proc, 0xb0), None);
    }

    /// Nothing follows a death notice in a read: the process's next call
    /// waits for another one, and may go to another thread.
    #[test]
    fn a_death_notice_ends_the_read() {
        let hub = Hub::default();
        let (sm, dying, client) = (open(&hub, "/dev/binder").unwrap(), open(&hub, "/dev/binder").unwrap(), open(&hub, "/dev/binder").unwrap());
        let ctx = sm.ctx.clone();
        ctx.set_buffer(sm.proc, 0x10000, 0x10000).unwrap();
        ctx.set_context_mgr(sm.proc, 0, 0, 0).unwrap();
        let mut m = vec![0u8; 256];
        put32(&mut m, 0, T_BINDER);
        put64(&mut m, 8, 0xb0);
        let mem = Flat(m);
        for t in [1, 2] {
            ctx.write(sm.proc, t, bc::ENTER_LOOPER, &[], &mem).unwrap();
        }
        ctx.write(dying.proc, 5, bc::TRANSACTION, &txn(0, 7, TF_ONE_WAY, (0, 24), (100, 8)), &mem).unwrap();
        ctx.read(sm.proc, 1, 1024).unwrap();
        ctx.write(sm.proc, 1, bc::ACQUIRE, &1u32.to_le_bytes(), &mem).unwrap();
        let mut d = 1u32.to_le_bytes().to_vec();
        d.extend(0xdeadu64.to_le_bytes());
        ctx.write(sm.proc, 1, bc::REQUEST_DEATH_NOTIFICATION, &d, &mem).unwrap();
        drop(dying);
        ctx.write(client.proc, 6, bc::TRANSACTION, &txn(0, 9, 0, (0, 4), (0, 0)), &mem).unwrap();
        let mut ok = true;
        let i = ctx.read_in(sm.proc, 1, 1024, &mut ok).unwrap();
        assert_eq!(u32_at(&i.head, 0), br::DEAD_BINDER);
        assert!(i.txn, "the read ends here");
        assert_eq!(u32_at(&ctx.read(sm.proc, 2, 1024).unwrap().head, 0), br::TRANSACTION);
    }

    #[test]
    fn call_through_the_context_manager_and_back() {
        let hub = Hub::default();
        let (sm, client) = (open(&hub, "/dev/binder").unwrap(), open(&hub, "/dev/binder").unwrap());
        let ctx = sm.ctx.clone();
        ctx.set_buffer(sm.proc, 0x10000, 0x10000).unwrap();
        ctx.set_buffer(client.proc, 0x20000, 0x10000).unwrap();
        ctx.set_context_mgr(sm.proc, 0, 0, 0).unwrap();
        ctx.write(sm.proc, 1, bc::ENTER_LOOPER, &[], &Flat(vec![])).unwrap();

        // The client passes one of its objects (a BBinder at 0xb0) to handle 0.
        let mut m = vec![0u8; 256];
        put32(&mut m, 0, T_BINDER);
        put64(&mut m, 8, 0xb0);
        put64(&mut m, 16, 0xc0);
        let tr = txn(0, 7, 0, (0, 24), (100, 8));
        let mem = Flat(m);
        ctx.write(client.proc, 2, bc::TRANSACTION, &tr, &mem).unwrap();
        // The sending thread itself is asked to hold its object (a remote
        // ref now exists) before the call completes, as on Linux: it could
        // drop the object as soon as the call returns.
        assert_eq!(cmds(&ctx, client.proc, 2), [br::INCREFS, br::ACQUIRE, br::TRANSACTION_COMPLETE]);
        let item = ctx.read(sm.proc, 1, 1024).unwrap();
        assert_eq!(u32_at(&item.head, 0), br::TRANSACTION);
        let (addr, bytes, _) = item.mem.unwrap();
        assert_eq!(addr, 0x10000);
        assert_eq!(u32_at(&bytes, 0), T_HANDLE, "the object arrives as a handle");
        assert_eq!(u32_at(&bytes, 8), 1);

        // servicemanager calls back on that handle while still handling the
        // client's call: the nested call goes to the very client thread
        // that waits (the refcount requests wait for a looper thread).
        let mut m = vec![0u8; 64];
        put32(&mut m, 0, 0xfeed);
        let none = Flat(m);
        ctx.write(sm.proc, 1, bc::TRANSACTION, &txn(1, 9, 0, (0, 4), (0, 0)), &none).unwrap();
        assert_eq!(cmds(&ctx, sm.proc, 1), [br::TRANSACTION_COMPLETE]);
        let item = ctx.read(client.proc, 2, 1024).unwrap();
        assert_eq!(u32_at(&item.head, 0), br::TRANSACTION);
        assert_eq!(u64_at(&item.head, 4), 0xb0, "delivered to the object's address");
        assert_eq!(u64_at(&item.head, 12), 0xc0);
        assert_eq!(item.mem.unwrap().0, 0x20000);
        assert!(ctx.read(client.proc, 2, 1024).is_none());

        // The client replies to the nested call, then servicemanager to the first.
        ctx.write(client.proc, 2, bc::REPLY, &txn(0, 0, 0, (0, 4), (0, 0)), &none).unwrap();
        assert_eq!(cmds(&ctx, client.proc, 2), [br::TRANSACTION_COMPLETE]);
        assert_eq!(cmds(&ctx, sm.proc, 1), [br::REPLY]);
        ctx.write(sm.proc, 1, bc::REPLY, &txn(0, 0, 0, (0, 4), (0, 0)), &none).unwrap();
        assert_eq!(cmds(&ctx, sm.proc, 1), [br::TRANSACTION_COMPLETE]);
        assert_eq!(cmds(&ctx, client.proc, 2), [br::REPLY]);

        // (A looper thread of the client has nothing left to do.)
        ctx.write(client.proc, 3, bc::ENTER_LOOPER, &[], &none).unwrap();
        assert_eq!(cmds(&ctx, client.proc, 3), []);

        // servicemanager keeps a strong ref, frees the buffer, watches for death.
        ctx.write(sm.proc, 1, bc::ACQUIRE, &1u32.to_le_bytes(), &none).unwrap();
        ctx.write(sm.proc, 1, bc::FREE_BUFFER, &0x10000u64.to_le_bytes(), &none).unwrap();
        let mut d = 1u32.to_le_bytes().to_vec();
        d.extend(0xdeadu64.to_le_bytes());
        ctx.write(sm.proc, 1, bc::REQUEST_DEATH_NOTIFICATION, &d, &none).unwrap();
        assert!(cmds(&ctx, client.proc, 3).is_empty(), "still held: no release");

        drop(client);
        let item = ctx.read(sm.proc, 1, 1024).unwrap();
        assert_eq!((u32_at(&item.head, 0), u64_at(&item.head, 4)), (br::DEAD_BINDER, 0xdead));
        ctx.write(sm.proc, 1, bc::TRANSACTION, &txn(1, 9, 0, (0, 4), (0, 0)), &none).unwrap();
        assert_eq!(cmds(&ctx, sm.proc, 1), [br::DEAD_REPLY], "calls to a dead process fail");
    }
}
