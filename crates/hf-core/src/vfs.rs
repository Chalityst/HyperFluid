//! Guest filesystem and file descriptor table.
//!
//! Guest paths are resolved against a host directory (the guest's `/`).
//! `..` can never climb above that root. A few device nodes are virtual:
//! `/dev/null`, `/dev/zero`, `/dev/urandom` and `/dev/random`.
//! Without a root, only the virtual devices exist.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::rc::Rc;

use crate::memory::{Shm, ShmRef};
use crate::ipc::{Clock, Epoll, EventFd, PipeEnd, Ready, Registry, Sock, TimerFd, Wait};
pub use crate::ipc::{PIPE_CAP, POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub mod errno {
    pub const EPERM: i64 = 1;
    pub const ENOENT: i64 = 2;
    pub const ESRCH: i64 = 3;
    pub const ENOEXEC: i64 = 8;
    pub const EIO: i64 = 5;
    pub const EBADF: i64 = 9;
    pub const EAGAIN: i64 = 11;
    pub const ENOMEM: i64 = 12;
    pub const E2BIG: i64 = 7;
    pub const EACCES: i64 = 13;
    pub const EFAULT: i64 = 14;
    pub const EBUSY: i64 = 16;
    pub const EEXIST: i64 = 17;
    pub const ENODEV: i64 = 19;
    pub const ENOTDIR: i64 = 20;
    pub const EISDIR: i64 = 21;
    pub const EINVAL: i64 = 22;
    pub const EMFILE: i64 = 24;
    pub const ENOTTY: i64 = 25;
    pub const ENOSPC: i64 = 28;
    pub const ESPIPE: i64 = 29;
    pub const EPIPE: i64 = 32;
    pub const ENOSYS: i64 = 38;
    pub const ENOTEMPTY: i64 = 39;
    pub const ETIMEDOUT: i64 = 110;
    pub const EMSGSIZE: i64 = 90;
    pub const EPROTOTYPE: i64 = 91;
    pub const ESOCKTNOSUPPORT: i64 = 94;
    pub const EOPNOTSUPP: i64 = 95;
    pub const EAFNOSUPPORT: i64 = 97;
    pub const EADDRINUSE: i64 = 98;
    pub const EISCONN: i64 = 106;
    pub const ENOTCONN: i64 = 107;
    pub const ECONNREFUSED: i64 = 111;
    pub const ENOTSOCK: i64 = 88;
    pub const ECHILD: i64 = 10;
    pub const ELOOP: i64 = 40;
    /// Internal, never returned to the guest: the call must wait (the
    /// process layer blocks the thread and retries the syscall later).
    pub const EBLOCK: i64 = 1 << 20;
}
use errno::*;

pub const AT_FDCWD: i64 = -100;
pub const O_ACCMODE: u64 = 3;
pub const O_RDWR: u64 = 2;
pub const O_CREAT: u64 = 0o100;
pub const O_EXCL: u64 = 0o200;
pub const O_TRUNC: u64 = 0o1000;
pub const O_APPEND: u64 = 0o2000;
pub const O_NONBLOCK: u64 = 0o4000;
pub const O_DIRECTORY: u64 = 0o40000;
pub const O_NOFOLLOW: u64 = 0o100000;
pub const O_CLOEXEC: u64 = 0o2000000;


const S_IFIFO: u32 = 0o010000;
const S_IFCHR: u32 = 0o020000;
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;
const S_IFSOCK: u32 = 0o140000;
/// Symlinks followed in one lookup before ELOOP, as on Linux.
const MAX_HOPS: u32 = 40;

/// Is this (unfollowed) metadata a link the host would follow? On Windows
/// that is any reparse point: symlinks *and* directory junctions, which any
/// user can create and `FileType::is_symlink` does not report.
fn is_link(md: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        md.file_type().is_symlink() || md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    md.file_type().is_symlink()
}

fn io_errno(e: &std::io::Error) -> i64 {
    // Windows: "a required privilege is not held" (e.g. creating a symlink).
    if cfg!(windows) && e.raw_os_error() == Some(1314) {
        return EPERM;
    }
    match e.kind() {
        ErrorKind::NotFound => ENOENT,
        ErrorKind::PermissionDenied => EACCES,
        ErrorKind::AlreadyExists => EEXIST,
        ErrorKind::NotADirectory => ENOTDIR,
        ErrorKind::IsADirectory => EISDIR,
        ErrorKind::DirectoryNotEmpty => ENOTEMPTY,
        _ => EIO,
    }
}

/// Stable inode number for a guest path.
fn ino(path: &str) -> u64 {
    path.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3)) >> 1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dev {
    Null,
    Zero,
    Random,
    /// The kernel log: each write is printed to stderr (`dmesg`).
    Kmsg,
}

pub enum Node {
    Stdin,
    Stdout,
    Stderr,
    Dev(Dev),
    Pipe(PipeEnd),
    Sock(Sock),
    Event(Rc<RefCell<EventFd>>),
    Timer(Rc<RefCell<TimerFd>>),
    Epoll(Rc<RefCell<Epoll>>),
    /// Shared memory (memfd or `/dev/ashmem`), with its file position.
    Shm(ShmRef, Rc<Cell<u64>>),
    /// An open binder device.
    Binder(Rc<crate::binder::BinderFile>),
    File(File),
    /// A directory; entries are listed when first read: (inode, d_type, name).
    Dir(Option<Vec<(u64, u8, String)>>, usize),
}

pub struct Fd {
    pub node: Node,
    /// Normalized guest path ("" for stdio).
    pub path: String,
    pub flags: u64,
    pub cloexec: bool,
}

/// Linux `struct stat` fields we fill in.
pub struct Stat {
    pub ino: u64,
    pub mode: u32,
    pub size: u64,
    pub mtime: u64,
    pub rdev: u64,
}

impl Stat {
    pub fn is_dir(&self) -> bool {
        self.mode & 0o170000 == S_IFDIR
    }

    /// Serialize as the AArch64 (asm-generic) 128-byte `struct stat`.
    pub fn to_bytes(&self) -> [u8; 128] {
        let mut b = [0u8; 128];
        let mut put = |off: usize, v: &[u8]| b[off..off + v.len()].copy_from_slice(v);
        put(0, &1u64.to_le_bytes()); // st_dev
        put(8, &self.ino.to_le_bytes());
        put(16, &self.mode.to_le_bytes());
        put(20, &1u32.to_le_bytes()); // st_nlink
        put(32, &self.rdev.to_le_bytes());
        put(48, &self.size.to_le_bytes());
        put(56, &4096u32.to_le_bytes()); // st_blksize
        put(64, &self.size.div_ceil(512).to_le_bytes()); // st_blocks
        for off in [72, 88, 104] {
            put(off, &self.mtime.to_le_bytes());
        }
        b
    }
}

pub struct Vfs {
    root: Option<PathBuf>,
    pub cwd: String,
    fds: Vec<Option<Fd>>,
    rng: u64,
    /// The virtual clock (shared by the whole guest; timers read it).
    pub clock: Clock,
    /// Listening Unix-socket names (shared by the whole guest).
    pub sockets: Registry,
    /// Guest symlinks the host can't hold (Windows without Developer
    /// Mode): guest path -> target, kept in `<root>/.symlinks`.
    links: Links,
    /// Binder devices (shared by the whole guest).
    pub binder: crate::binder::Hub,
    /// Android's property service (with a guest root; shared by the whole guest).
    pub props: Option<crate::props::ServiceRef>,
    /// Android's log daemon socket (with a guest root; shared).
    pub logd: Option<crate::logd::LogdRef>,
}

/// Normalize a guest path: absolute, no `.`/`..`/empty components.
pub fn normalize(base: &str, path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let full = if path.starts_with('/') { path.to_string() } else { format!("{base}/{path}") };
    for c in full.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    format!("/{}", parts.join("/"))
}

fn device(path: &str) -> Option<Dev> {
    match path {
        "/dev/null" => Some(Dev::Null),
        "/dev/zero" => Some(Dev::Zero),
        "/dev/kmsg" => Some(Dev::Kmsg),
        // ftrace markers (atrace): accepted and dropped.
        "/sys/kernel/tracing/trace_marker" | "/sys/kernel/debug/tracing/trace_marker" => Some(Dev::Null),
        "/dev/urandom" | "/dev/random" => Some(Dev::Random),
        _ => None,
    }
}

pub const F_SEAL_SEAL: u32 = 1;
pub const F_SEAL_SHRINK: u32 = 2;
pub const F_SEAL_GROW: u32 = 4;
pub const F_SEAL_WRITE: u32 = 8;
pub const F_SEAL_FUTURE_WRITE: u32 = 16;

/// Guest symlinks kept in a table (see [`Vfs::symlink`]).
pub type Links = Rc<RefCell<std::collections::BTreeMap<String, String>>>;

/// Name of a symlink table: in the root, or in a directory up to two
/// levels under it (paths there are relative to that directory, as
/// `hf image extract` writes them for each partition or APEX).
pub const SYMLINK_TABLE: &str = ".symlinks";

fn load_links(root: Option<&Path>) -> std::collections::BTreeMap<String, String> {
    let mut m = std::collections::BTreeMap::new();
    let Some(root) = root else { return m };
    let mut tables = vec![(String::new(), root.join(SYMLINK_TABLE))];
    let mut dirs = vec![(String::new(), root.to_path_buf(), 0)];
    while let Some((g, dir, depth)) = dirs.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                let g = format!("{g}/{}", e.file_name().to_string_lossy());
                tables.push((g.clone(), e.path().join(SYMLINK_TABLE)));
                if depth < 1 {
                    dirs.push((g, e.path(), depth + 1));
                }
            }
        }
    }
    for (prefix, file) in tables {
        let Ok(text) = fs::read_to_string(&file) else { continue };
        for line in text.lines() {
            if let Some((p, t)) = line.split_once(" -> ") {
                m.insert(normalize("/", &format!("{prefix}{p}")), t.to_string());
            }
        }
    }
    m
}

pub enum WriteTo<'a> {
    /// Bytes for the process's stdout/stderr sink.
    Out(&'a [u8]),
    Done(i64),
}

impl Vfs {
    pub fn new(root: Option<PathBuf>) -> Self {
        Self::with_clock(root, Rc::new(Cell::new(0)))
    }

    pub fn with_clock(root: Option<PathBuf>, clock: Clock) -> Self {
        let root_dir = root.clone();
        let stdio = |node, path: &str| Some(Fd { node, path: path.into(), flags: 0, cloexec: false });
        let sockets: Registry = Rc::new(RefCell::new(HashMap::new()));
        let props = root.as_deref().map(|r| crate::props::Service::from_root(r, &sockets));
        let logd = root.as_ref().map(|_| crate::logd::Logd::start(&sockets));
        Self {
            root,
            cwd: "/".into(),
            fds: vec![stdio(Node::Stdin, ""), stdio(Node::Stdout, ""), stdio(Node::Stderr, "")],
            rng: 0x2545_f491_4f6c_dd1d,
            clock,
            sockets,
            binder: Default::default(),
            props,
            logd,
            links: Rc::new(RefCell::new(load_links(root_dir.as_deref()))),
        }
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Host path for a guest path with no symlinks left in it (see [`Vfs::walk`]).
    ///
    /// Each guest component must be one plain file name to the host too.
    /// Otherwise pushing it could leave the root: on Windows `C:` or `\\x`
    /// replaces the whole path, `a\..\..` climbs, and `a:b` names a data
    /// stream. Such names simply don't exist in the guest (ENOENT).
    fn map(&self, real: &str) -> Result<PathBuf, i64> {
        use std::path::Component;
        let mut p = self.root.clone().ok_or(ENOENT)?;
        for c in real.split('/').filter(|c| !c.is_empty()) {
            let mut comps = Path::new(c).components();
            let plain = matches!(comps.next(), Some(Component::Normal(n)) if n == c) && comps.next().is_none();
            if !plain || (cfg!(windows) && c.contains([':', '\\'])) {
                return Err(ENOENT);
            }
            p.push(c);
        }
        Ok(p)
    }

    /// Resolve symlinks in a guest path *inside the guest*: the host never
    /// follows a link, so a link (absolute or full of `..`) cannot point
    /// outside the root. An absolute target is relative to the guest `/`.
    /// With `follow_last` false, a symlink as the last component is kept
    /// (for lstat, readlink, unlink, rename).
    pub fn walk(&self, gpath: &str, follow_last: bool) -> Result<String, i64> {
        let mut todo: VecDeque<String> = gpath.split('/').map(String::from).collect();
        let mut done: Vec<String> = Vec::new();
        let mut hops = 0;
        while let Some(c) = todo.pop_front() {
            match c.as_str() {
                "" | "." => continue,
                ".." => {
                    done.pop();
                    continue;
                }
                _ => {}
            }
            done.push(c);
            if todo.iter().all(|c| c.is_empty() || c == ".") && !follow_last {
                break;
            }
            let g = format!("/{}", done.join("/"));
            let target = match self.links.borrow().get(&g) {
                Some(t) => t.clone(),
                None => {
                    let host = self.map(&g)?;
                    let Ok(md) = fs::symlink_metadata(&host) else { continue };
                    if !is_link(&md) {
                        continue;
                    }
                    fs::read_link(&host).map_err(|e| io_errno(&e))?.to_string_lossy().replace('\\', "/")
                }
            };
            hops += 1;
            if hops > MAX_HOPS {
                return Err(ELOOP);
            }
            done.pop();
            if target.starts_with('/') {
                done.clear();
            }
            for (i, t) in target.split('/').enumerate() {
                todo.insert(i, t.to_string());
            }
        }
        Ok(format!("/{}", done.join("/")))
    }

    /// Host path for a guest path, symlinks resolved inside the guest.
    fn host(&self, gpath: &str, follow_last: bool) -> Result<PathBuf, i64> {
        self.map(&self.walk(gpath, follow_last)?)
    }

    /// Host path for a guest path (symlinks resolved inside the guest root).
    pub fn host_path(&self, gpath: &str) -> Option<PathBuf> {
        self.host(gpath, true).ok()
    }

    pub fn fd(&self, fd: i64) -> Result<&Fd, i64> {
        usize::try_from(fd).ok().and_then(|i| self.fds.get(i)).and_then(|f| f.as_ref()).ok_or(EBADF)
    }

    fn fd_mut(&mut self, fd: i64) -> Result<&mut Fd, i64> {
        usize::try_from(fd).ok().and_then(|i| self.fds.get_mut(i)).and_then(|f| f.as_mut()).ok_or(EBADF)
    }

    /// Resolve `path` relative to `dirfd` into a normalized guest path.
    pub fn resolve(&self, dirfd: i64, path: &str) -> Result<String, i64> {
        if path.starts_with('/') {
            return Ok(normalize("/", path));
        }
        let base = if dirfd == AT_FDCWD {
            self.cwd.clone()
        } else {
            let f = self.fd(dirfd)?;
            if !matches!(f.node, Node::Dir(..)) {
                return Err(ENOTDIR);
            }
            f.path.clone()
        };
        Ok(normalize(&base, path))
    }

    fn install(&mut self, fd: Fd, min: usize) -> Result<i64, i64> {
        let slot = (min..self.fds.len()).find(|&i| self.fds[i].is_none());
        let i = match slot {
            Some(i) => i,
            None => {
                if self.fds.len() >= 1024 {
                    return Err(EMFILE);
                }
                let i = self.fds.len().max(min);
                self.fds.resize_with(i + 1, || None);
                i
            }
        };
        self.fds[i] = Some(fd);
        Ok(i as i64)
    }

    pub fn open(&mut self, dirfd: i64, path: &str, flags: u64) -> Result<i64, i64> {
        let gpath = self.resolve(dirfd, path)?;
        let cloexec = flags & O_CLOEXEC != 0;
        let nofollow = flags & O_NOFOLLOW != 0;
        // The path the file really has: symlinks resolved inside the guest.
        let gpath = self.walk(&gpath, !nofollow)?;
        if let Some(b) = crate::binder::open(&self.binder, &gpath) {
            return self.install(Fd { node: Node::Binder(b), path: gpath, flags, cloexec }, 0);
        }
        if let (crate::props::AREA_PATH, Some(p)) = (gpath.as_str(), &self.props) {
            // The property area, mapped read-only by every process.
            let node = Node::Shm(p.borrow().area(), Rc::new(Cell::new(0)));
            return self.install(Fd { node, path: gpath, flags, cloexec }, 0);
        }
        if gpath == "/dev/ashmem" {
            // Android shared memory: a fresh region, sized by ioctl.
            let node = Node::Shm(Shm::new(0, ""), Rc::new(Cell::new(0)));
            return self.install(Fd { node, path: gpath, flags, cloexec }, 0);
        }
        if let Some(dev) = device(&gpath) {
            return self.install(Fd { node: Node::Dev(dev), path: gpath, flags, cloexec }, 0);
        }
        let host = self.map(&gpath)?;
        if nofollow && fs::symlink_metadata(&host).is_ok_and(|m| is_link(&m)) {
            return Err(ELOOP);
        }
        let node = if host.is_dir() {
            if flags & O_ACCMODE != 0 {
                return Err(EISDIR);
            }
            Node::Dir(None, 0)
        } else {
            if flags & O_DIRECTORY != 0 {
                return Err(if host.exists() { ENOTDIR } else { ENOENT });
            }
            let acc = flags & O_ACCMODE;
            let mut o = OpenOptions::new();
            o.read(acc != 1).write(acc != 0).append(flags & O_APPEND != 0);
            if flags & O_CREAT != 0 {
                if flags & O_EXCL != 0 {
                    o.create_new(true);
                } else {
                    o.create(true);
                }
            }
            if flags & O_TRUNC != 0 && acc != 0 {
                o.truncate(true);
            }
            Node::File(o.open(&host).map_err(|e| io_errno(&e))?)
        };
        self.install(Fd { node, path: gpath, flags, cloexec }, 0)
    }

    pub fn close(&mut self, fd: i64) -> Result<(), i64> {
        self.fd(fd)?;
        self.fds[fd as usize] = None;
        Ok(())
    }

    /// A new descriptor for the same open file (shared offset, like POSIX `dup`).
    fn copy_fd(f: &Fd, cloexec: bool) -> Result<Fd, i64> {
        let node = match &f.node {
            Node::Stdin => Node::Stdin,
            Node::Stdout => Node::Stdout,
            Node::Stderr => Node::Stderr,
            Node::Dev(d) => Node::Dev(*d),
            Node::Pipe(e) => Node::Pipe(e.clone()),
            Node::Sock(s) => Node::Sock(s.clone()),
            Node::Event(e) => Node::Event(e.clone()),
            Node::Timer(t) => Node::Timer(t.clone()),
            Node::Epoll(e) => Node::Epoll(e.clone()),
            Node::Shm(s, pos) => Node::Shm(s.clone(), pos.clone()),
            Node::Binder(b) => Node::Binder(b.clone()),
            Node::File(h) => Node::File(h.try_clone().map_err(|e| io_errno(&e))?),
            Node::Dir(e, p) => Node::Dir(e.clone(), *p),
        };
        Ok(Fd { node, path: f.path.clone(), flags: f.flags, cloexec })
    }

    /// The descriptor table a `fork`ed child inherits.
    pub fn fork(&self) -> Result<Vfs, i64> {
        let fds = self.fds.iter().map(|f| f.as_ref().map(|f| Self::copy_fd(f, f.cloexec)).transpose()).collect::<Result<_, _>>()?;
        Ok(Vfs {
            root: self.root.clone(),
            cwd: self.cwd.clone(),
            fds,
            rng: self.rng ^ 0x9e37_79b9,
            clock: self.clock.clone(),
            sockets: self.sockets.clone(),
            binder: self.binder.clone(),
            props: self.props.clone(),
            logd: self.logd.clone(),
            links: self.links.clone(),
        })
    }

    /// Close every descriptor marked close-on-exec (at `execve`).
    pub fn close_on_exec(&mut self) {
        for f in &mut self.fds {
            if f.as_ref().is_some_and(|f| f.cloexec) {
                *f = None;
            }
        }
    }

    /// What `fd`'s readiness depends on.
    pub fn ready_of(&self, fd: i64) -> Result<Ready, i64> {
        Ok(match &self.fd(fd)?.node {
            Node::Pipe(e) => e.ready(),
            Node::Sock(s) => s.ready(),
            Node::Event(e) => Ready::Event(e.clone()),
            Node::Timer(t) => Ready::Timer(t.clone()),
            Node::Epoll(e) => Ready::Epoll(e.clone()),
            Node::Binder(b) => Ready::Binder(b.ctx.clone(), b.proc, None),
            Node::Stdin | Node::Stdout | Node::Stderr | Node::Dev(_) | Node::Shm(..) | Node::File(_) | Node::Dir(..) => Ready::Always,
        })
    }

    /// `poll` readiness of `fd` for `events` (POLLERR/POLLHUP/POLLNVAL are
    /// always reported). Files and devices are always ready.
    pub fn poll(&self, fd: i64, events: i16) -> i16 {
        match self.ready_of(fd) {
            Ok(r) => r.revents() & (events | POLLERR | POLLHUP | POLLNVAL),
            Err(_) => POLLNVAL,
        }
    }

    /// The condition a blocked read (or write) on `fd` waits for.
    pub fn wait_on(&self, fd: i64, write: bool) -> Option<Wait> {
        match self.ready_of(fd).ok()? {
            Ready::Always => None,
            ready => Some(Wait { ready, events: if write { POLLOUT } else { POLLIN } }),
        }
    }

    /// `F_SETFL`: only O_NONBLOCK and O_APPEND can change.
    pub fn set_status_flags(&mut self, fd: i64, flags: u64) -> Result<(), i64> {
        let f = self.fd_mut(fd)?;
        let m = O_NONBLOCK | O_APPEND;
        f.flags = (f.flags & !m) | (flags & m);
        Ok(())
    }

    /// Create a pipe; returns (read fd, write fd).
    pub fn pipe(&mut self, flags: u64) -> Result<(i64, i64), i64> {
        let p = crate::ipc::Pipe::new(false);
        let cloexec = flags & O_CLOEXEC != 0;
        let nb = flags & O_NONBLOCK;
        let r = self.install(Fd { node: Node::Pipe(PipeEnd::new(&p, false)), path: "pipe:".into(), flags: nb, cloexec }, 0)?;
        let w = self.install(Fd { node: Node::Pipe(PipeEnd::new(&p, true)), path: "pipe:".into(), flags: 1 | nb, cloexec }, 0)?;
        Ok((r, w))
    }

    pub fn dup(&mut self, fd: i64, min: usize, exact: Option<usize>, cloexec: bool) -> Result<i64, i64> {
        let new = Self::copy_fd(self.fd(fd)?, cloexec)?;
        match exact {
            Some(i) => {
                if i >= 1024 {
                    return Err(EBADF);
                }
                if self.fds.len() <= i {
                    self.fds.resize_with(i + 1, || None);
                }
                self.fds[i] = Some(new);
                Ok(i as i64)
            }
            None => self.install(new, min),
        }
    }

    pub fn set_cloexec(&mut self, fd: i64, on: bool) -> Result<(), i64> {
        self.fd_mut(fd)?.cloexec = on;
        Ok(())
    }

    pub fn read(&mut self, fd: i64, buf: &mut [u8]) -> Result<usize, i64> {
        self.read_ext(fd, buf, false)
    }

    /// `read`, or `recv` with MSG_DONTWAIT when `dontwait` is set.
    pub fn read_ext(&mut self, fd: i64, buf: &mut [u8], dontwait: bool) -> Result<usize, i64> {
        let rng = &mut self.rng;
        let f = usize::try_from(fd).ok().and_then(|i| self.fds.get_mut(i)).and_then(|f| f.as_mut()).ok_or(EBADF)?;
        if f.flags & O_ACCMODE == 1 {
            return Err(EBADF);
        }
        let nb = dontwait || f.flags & O_NONBLOCK != 0;
        match &mut f.node {
            Node::Stdin => Ok(0), // no input attached yet: EOF
            Node::Stdout | Node::Stderr => Err(EBADF),
            Node::Dev(Dev::Null | Dev::Kmsg) => Ok(0),
            Node::Dev(Dev::Zero) => {
                buf.fill(0);
                Ok(buf.len())
            }
            Node::Dev(Dev::Random) => {
                for b in buf.iter_mut() {
                    *rng ^= *rng << 13;
                    *rng ^= *rng >> 7;
                    *rng ^= *rng << 17;
                    *b = (*rng >> 24) as u8;
                }
                Ok(buf.len())
            }
            Node::Pipe(e) => e.read(buf, nb),
            Node::Sock(s) => s.read(buf, nb),
            Node::Event(e) => e.borrow_mut().read(buf, nb),
            Node::Timer(t) => t.borrow_mut().read(buf, nb),
            Node::Epoll(_) | Node::Binder(_) => Err(EINVAL),
            Node::Shm(s, pos) => {
                let n = s.borrow().read_at(pos.get() as usize, buf);
                pos.set(pos.get() + n as u64);
                Ok(n)
            }
            Node::File(h) => h.read(buf).map_err(|e| io_errno(&e)),
            Node::Dir(..) => Err(EISDIR),
        }
    }

    pub fn pread(&mut self, fd: i64, buf: &mut [u8], off: u64) -> Result<usize, i64> {
        match &mut self.fd_mut(fd)?.node {
            Node::File(h) => {
                let cur = h.stream_position().map_err(|e| io_errno(&e))?;
                h.seek(SeekFrom::Start(off)).map_err(|e| io_errno(&e))?;
                let mut n = 0;
                while n < buf.len() {
                    match h.read(&mut buf[n..]) {
                        Ok(0) => break,
                        Ok(k) => n += k,
                        Err(e) => return Err(io_errno(&e)),
                    }
                }
                h.seek(SeekFrom::Start(cur)).map_err(|e| io_errno(&e))?;
                Ok(n)
            }
            Node::Shm(s, _) => Ok(s.borrow().read_at(off as usize, buf)),
            Node::Dir(..) => Err(EISDIR),
            _ => Err(ESPIPE),
        }
    }

    pub fn write<'a>(&mut self, fd: i64, data: &'a [u8]) -> Result<WriteTo<'a>, i64> {
        self.write_ext(fd, data, false)
    }

    /// `write`, or `send` with MSG_DONTWAIT when `dontwait` is set.
    pub fn write_ext<'a>(&mut self, fd: i64, data: &'a [u8], dontwait: bool) -> Result<WriteTo<'a>, i64> {
        let f = self.fd_mut(fd)?;
        if f.flags & O_ACCMODE == 0 && matches!(f.node, Node::File(_) | Node::Dev(_)) {
            return Err(EBADF);
        }
        let nb = dontwait || f.flags & O_NONBLOCK != 0;
        let done = |r: Result<usize, i64>| r.map(|n| WriteTo::Done(n as i64));
        match &mut f.node {
            Node::Stdout | Node::Stderr => Ok(WriteTo::Out(data)),
            Node::Stdin | Node::Dir(..) | Node::Epoll(_) | Node::Timer(_) => Err(EBADF),
            Node::Binder(_) => Err(EINVAL),
            Node::Dev(d) => {
                if *d == Dev::Kmsg {
                    // "<priority>text": print the text.
                    let s = String::from_utf8_lossy(data);
                    let s = s.trim_end();
                    let s = s.strip_prefix('<').and_then(|r| r.split_once('>')).map_or(s, |(_, t)| t);
                    eprintln!("[kmsg] {s}");
                }
                Ok(WriteTo::Done(data.len() as i64))
            }
            Node::Pipe(e) if !e.write => Err(EBADF),
            Node::Pipe(e) => done(e.write(data, nb)),
            Node::Sock(s) => done(s.write(data, nb)),
            Node::Event(e) => done(e.borrow_mut().write(data, nb)),
            Node::Shm(s, pos) => {
                let at = if f.flags & O_APPEND != 0 { s.borrow().len() as u64 } else { pos.get() };
                Self::shm_write(s, at, data)?;
                pos.set(at + data.len() as u64);
                Ok(WriteTo::Done(data.len() as i64))
            }
            Node::File(h) => h.write(data).map(|n| WriteTo::Done(n as i64)).map_err(|e| io_errno(&e)),
        }
    }

    pub fn pwrite(&mut self, fd: i64, data: &[u8], off: u64) -> Result<usize, i64> {
        match &mut self.fd_mut(fd)?.node {
            Node::File(h) => {
                let cur = h.stream_position().map_err(|e| io_errno(&e))?;
                h.seek(SeekFrom::Start(off)).map_err(|e| io_errno(&e))?;
                let r = h.write_all(data).map_err(|e| io_errno(&e));
                h.seek(SeekFrom::Start(cur)).map_err(|e| io_errno(&e))?;
                r.map(|_| data.len())
            }
            Node::Shm(s, _) => Self::shm_write(s, off, data).map(|_| data.len()),
            _ => Err(ESPIPE),
        }
    }

    pub fn lseek(&mut self, fd: i64, off: i64, whence: u64) -> Result<u64, i64> {
        match &mut self.fd_mut(fd)?.node {
            Node::File(h) => {
                let pos = match whence {
                    0 => SeekFrom::Start(off as u64),
                    1 => SeekFrom::Current(off),
                    2 => SeekFrom::End(off),
                    _ => return Err(EINVAL),
                };
                h.seek(pos).map_err(|_| EINVAL)
            }
            Node::Dir(_, p) if whence == 0 && off == 0 => {
                *p = 0;
                Ok(0)
            }
            Node::Shm(s, pos) => {
                let base = match whence {
                    0 => 0,
                    1 => pos.get() as i64,
                    2 => s.borrow().len() as i64,
                    _ => return Err(EINVAL),
                };
                let to = u64::try_from(base + off).map_err(|_| EINVAL)?;
                pos.set(to);
                Ok(to)
            }
            Node::Dev(_) => Ok(0),
            _ => Err(ESPIPE),
        }
    }

    pub fn ftruncate(&mut self, fd: i64, len: u64) -> Result<(), i64> {
        match &mut self.fd_mut(fd)?.node {
            Node::File(h) => h.set_len(len).map_err(|e| io_errno(&e)),
            Node::Shm(s, _) => {
                let mut s = s.borrow_mut();
                let cur = s.len() as u64;
                if (len < cur && s.seals & F_SEAL_SHRINK != 0) || (len > cur && s.seals & F_SEAL_GROW != 0) {
                    return Err(EPERM);
                }
                s.set_len(len as usize);
                Ok(())
            }
            _ => Err(EINVAL),
        }
    }

    fn stat_host(gpath: &str, host: &Path) -> Result<Stat, i64> {
        let md = fs::metadata(host).map_err(|e| io_errno(&e))?;
        let mtime = md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
        // Windows has no exec bit: report regular files as executable.
        let mode = if md.is_dir() { S_IFDIR | 0o755 } else { S_IFREG | 0o755 };
        Ok(Stat { ino: ino(gpath), mode, size: if md.is_dir() { 4096 } else { md.len() }, mtime, rdev: 0 })
    }

    pub fn stat_path(&self, gpath: &str) -> Result<Stat, i64> {
        let real = self.walk(gpath, true)?;
        if device(&real).is_some() || matches!(real.as_str(), "/dev/binder" | "/dev/hwbinder" | "/dev/vndbinder" | "/dev/ashmem") {
            return Ok(Stat { ino: ino(&real), mode: S_IFCHR | 0o666, size: 0, mtime: 0, rdev: 0x103 });
        }
        if real == crate::props::AREA_PATH && self.props.is_some() {
            return Ok(Stat { ino: ino(&real), mode: S_IFREG | 0o444, size: 128 * 1024, mtime: 0, rdev: 0 });
        }
        Self::stat_host(&real, &self.map(&real)?)
    }

    /// `lstat`: like [`Vfs::stat_path`], but a final symlink is reported itself.
    pub fn lstat_path(&self, gpath: &str) -> Result<Stat, i64> {
        let real = self.walk(gpath, false)?;
        if let Some(t) = self.links.borrow().get(&real) {
            return Ok(Stat { ino: ino(&real), mode: S_IFLNK | 0o777, size: t.len() as u64, mtime: 0, rdev: 0 });
        }
        let host = self.map(&real)?;
        match fs::symlink_metadata(&host) {
            Ok(md) if is_link(&md) => {
                let len = self.readlink(&real)?.len() as u64;
                Ok(Stat { ino: ino(&real), mode: S_IFLNK | 0o777, size: len, mtime: 0, rdev: 0 })
            }
            _ => self.stat_path(&real),
        }
    }

    /// The target of the symlink at `gpath`, as stored (guest syntax).
    pub fn readlink(&self, gpath: &str) -> Result<String, i64> {
        if let Some(t) = self.links.borrow().get(&self.walk(gpath, false)?) {
            return Ok(t.clone());
        }
        let host = self.host(gpath, false)?;
        let md = fs::symlink_metadata(&host).map_err(|e| io_errno(&e))?;
        if !is_link(&md) {
            return Err(EINVAL);
        }
        let t = fs::read_link(&host).map_err(|e| io_errno(&e))?;
        Ok(t.to_string_lossy().replace('\\', "/"))
    }

    /// Create a symlink at `gpath` pointing to `target` (interpreted in the guest).
    /// Where the host can't make symlinks (Windows without Developer Mode
    /// or admin rights), the link goes in the guest's symlink table.
    pub fn symlink(&self, target: &str, gpath: &str) -> Result<(), i64> {
        let real = self.walk(gpath, false)?;
        let host = self.map(&real)?;
        if fs::symlink_metadata(&host).is_ok() || self.links.borrow().contains_key(&real) {
            return Err(EEXIST);
        }
        if !host.parent().is_some_and(Path::is_dir) {
            return Err(ENOENT);
        }
        #[cfg(unix)]
        let r = std::os::unix::fs::symlink(target, &host);
        #[cfg(windows)]
        let r = std::os::windows::fs::symlink_file(target.replace('/', "\\"), &host);
        match r {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::PermissionDenied || e.raw_os_error() == Some(1314) => {
                self.links.borrow_mut().insert(real, target.to_string());
                self.save_links()
            }
            Err(e) => Err(io_errno(&e)),
        }
    }

    fn save_links(&self) -> Result<(), i64> {
        let Some(root) = &self.root else { return Ok(()) };
        let text: String = self.links.borrow().iter().map(|(p, t)| format!("{p} -> {t}\n")).collect();
        fs::write(root.join(SYMLINK_TABLE), text).map_err(|e| io_errno(&e))
    }

    /// Hard link `to` -> the file at `from`.
    pub fn link(&self, from: &str, to: &str, follow: bool) -> Result<(), i64> {
        let (a, b) = (self.host(from, follow)?, self.host(to, false)?);
        fs::hard_link(a, b).map_err(|e| io_errno(&e))
    }

    pub fn fstat(&self, fd: i64) -> Result<Stat, i64> {
        let f = self.fd(fd)?;
        match &f.node {
            Node::Pipe(_) => Ok(Stat { ino: 0x7000 + fd as u64, mode: S_IFIFO | 0o600, size: 0, mtime: 0, rdev: 0 }),
            Node::Sock(_) => Ok(Stat { ino: 0x7400 + fd as u64, mode: S_IFSOCK | 0o777, size: 0, mtime: 0, rdev: 0 }),
            // Anonymous inodes: no file type bits, as on Linux.
            Node::Binder(_) => Ok(Stat { ino: 0x7e00 + fd as u64, mode: S_IFCHR | 0o666, size: 0, mtime: 0, rdev: 0x0a00 }),
            Node::Event(_) | Node::Timer(_) | Node::Epoll(_) => Ok(Stat { ino: 0x7800 + fd as u64, mode: 0o600, size: 0, mtime: 0, rdev: 0 }),
            Node::Stdin | Node::Stdout | Node::Stderr => {
                Ok(Stat { ino: 3 + fd as u64, mode: S_IFCHR | 0o620, size: 0, mtime: 0, rdev: 0x8800 })
            }
            Node::Shm(s, _) => {
                // (bionic refuses a property area others could write)
                let perm = if f.path == crate::props::AREA_PATH { 0o444 } else { 0o777 };
                Ok(Stat { ino: 0x7c00 + fd as u64, mode: S_IFREG | perm, size: s.borrow().len() as u64, mtime: 0, rdev: 0 })
            }
            Node::File(h) => {
                let md = h.metadata().map_err(|e| io_errno(&e))?;
                let mtime = md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
                Ok(Stat { ino: ino(&f.path), mode: S_IFREG | 0o755, size: md.len(), mtime, rdev: 0 })
            }
            _ => self.stat_path(&f.path),
        }
    }

    /// Fill `buf` with `linux_dirent64` records; returns bytes written.
    pub fn getdents(&mut self, fd: i64, cap: usize) -> Result<Vec<u8>, i64> {
        let host = {
            let f = self.fd(fd)?;
            if !matches!(f.node, Node::Dir(..)) {
                return Err(ENOTDIR);
            }
            (f.path.clone(), self.host(&f.path, true).ok())
        };
        let links = self.links.clone();
        let f = self.fd_mut(fd)?;
        let Node::Dir(entries, pos) = &mut f.node else { unreachable!() };
        if entries.is_none() {
            let (gpath, hpath) = &host;
            let parent = normalize(gpath, "..");
            let mut v = vec![(ino(gpath), 4u8, ".".to_string()), (ino(&parent), 4, "..".to_string())];
            if let Some(h) = hpath {
                let mut names: Vec<_> = fs::read_dir(h)
                    .map_err(|e| io_errno(&e))?
                    .filter_map(|e| e.ok())
                    .map(|e| {
                        let name = e.file_name().to_string_lossy().into_owned();
                        let dt = match e.metadata() {
                            Ok(m) if is_link(&m) => 10, // DT_LNK
                            Ok(m) if m.is_dir() => 4,
                            _ => 8,
                        };
                        (ino(&normalize(gpath, &name)), dt, name)
                    })
                    .collect();
                // Symlinks from the table, and the table itself hidden.
                let prefix = if gpath == "/" { "/".to_string() } else { format!("{gpath}/") };
                for (p, _) in links.borrow().range(prefix.clone()..) {
                    let Some(rest) = p.strip_prefix(&prefix) else { break };
                    if !rest.is_empty() && !rest.contains('/') && !names.iter().any(|n| n.2 == rest) {
                        names.push((ino(p), 10, rest.to_string()));
                    }
                }
                names.retain(|n| n.2 != SYMLINK_TABLE);
                names.sort_by(|a, b| a.2.cmp(&b.2));
                v.extend(names);
            }
            *entries = Some(v);
        }
        let list = entries.as_ref().unwrap();
        let mut out = Vec::new();
        while *pos < list.len() {
            let (ino, dt, name) = &list[*pos];
            let reclen = (19 + name.len() + 1).div_ceil(8) * 8;
            if out.len() + reclen > cap {
                if out.is_empty() {
                    return Err(EINVAL);
                }
                break;
            }
            let mut rec = vec![0u8; reclen];
            rec[0..8].copy_from_slice(&ino.to_le_bytes());
            rec[8..16].copy_from_slice(&((*pos + 1) as u64).to_le_bytes());
            rec[16..18].copy_from_slice(&(reclen as u16).to_le_bytes());
            rec[18] = *dt;
            rec[19..19 + name.len()].copy_from_slice(name.as_bytes());
            out.extend(rec);
            *pos += 1;
        }
        Ok(out)
    }

    pub fn mkdir(&self, gpath: &str) -> Result<(), i64> {
        fs::create_dir(self.host(gpath, false)?).map_err(|e| io_errno(&e))
    }

    pub fn unlink(&self, gpath: &str, dir: bool) -> Result<(), i64> {
        let real = self.walk(gpath, false)?;
        if self.links.borrow().contains_key(&real) {
            if dir {
                return Err(ENOTDIR);
            }
            self.links.borrow_mut().remove(&real);
            return self.save_links();
        }
        let h = self.host(gpath, false)?;
        let md = fs::symlink_metadata(&h).map_err(|e| io_errno(&e))?;
        if dir {
            if !md.is_dir() {
                return Err(ENOTDIR);
            }
            fs::remove_dir(h)
        } else {
            if md.is_dir() {
                return Err(EISDIR);
            }
            fs::remove_file(h)
        }
        .map_err(|e| io_errno(&e))
    }

    pub fn rename(&self, from: &str, to: &str) -> Result<(), i64> {
        let (a, b) = (self.host(from, false)?, self.host(to, false)?);
        fs::rename(a, b).map_err(|e| io_errno(&e))
    }

    pub fn chdir(&mut self, gpath: &str) -> Result<(), i64> {
        let real = self.walk(gpath, true)?;
        let st = self.stat_path(&real)?;
        if st.mode & S_IFDIR == 0 {
            return Err(ENOTDIR);
        }
        self.cwd = real;
        Ok(())
    }

    fn install_node(&mut self, node: Node, name: &str, flags: u64) -> Result<i64, i64> {
        let cloexec = flags & O_CLOEXEC != 0;
        self.install(Fd { node, path: name.into(), flags: O_RDWR | (flags & O_NONBLOCK), cloexec }, 0)
    }

    pub fn eventfd(&mut self, initial: u64, flags: u64) -> Result<i64, i64> {
        const EFD_SEMAPHORE: u64 = 1;
        self.install_node(Node::Event(EventFd::new(initial, flags & EFD_SEMAPHORE != 0)), "anon_inode:[eventfd]", flags)
    }

    pub fn timerfd(&mut self, realtime_offset: Option<u64>, flags: u64) -> Result<i64, i64> {
        let t = TimerFd::new(&self.clock, realtime_offset);
        self.install_node(Node::Timer(t), "anon_inode:[timerfd]", flags)
    }

    pub fn timer(&self, fd: i64) -> Result<Rc<RefCell<TimerFd>>, i64> {
        match &self.fd(fd)?.node {
            Node::Timer(t) => Ok(t.clone()),
            _ => Err(EINVAL),
        }
    }

    pub fn epoll_create(&mut self, flags: u64) -> Result<i64, i64> {
        self.install_node(Node::Epoll(Epoll::new()), "anon_inode:[eventpoll]", flags)
    }

    pub fn epoll(&self, fd: i64) -> Result<Rc<RefCell<Epoll>>, i64> {
        match &self.fd(fd)?.node {
            Node::Epoll(e) => Ok(e.clone()),
            _ => Err(EINVAL),
        }
    }

    /// `socket(AF_UNIX, type, 0)`; `ty` carries SOCK_NONBLOCK/SOCK_CLOEXEC.
    pub fn socket(&mut self, ty: u64) -> Result<i64, i64> {
        let stype = Self::sock_type(ty)?;
        self.install_node(Node::Sock(Sock::Fresh { stype, name: None }), "socket:", ty)
    }

    /// A netlink socket (`AF_NETLINK`): accepted, but nothing is ever
    /// announced on it (no SELinux policy reloads, no uevents). It reads
    /// from its own empty queue, so reads block or give EAGAIN.
    pub fn netlink(&mut self, ty: u64) -> Result<i64, i64> {
        let p = crate::ipc::Pipe::new(true);
        let s = Sock::Connected { stype: crate::ipc::SOCK_DGRAM, rx: Some(PipeEnd::new(&p, false)), tx: Some(PipeEnd::new(&p, true)), name: None, peer: None };
        self.install_node(Node::Sock(s), "socket:", ty)
    }

    pub fn socketpair(&mut self, ty: u64) -> Result<(i64, i64), i64> {
        let stype = Self::sock_type(ty)?;
        let (a, b) = Sock::pair(stype, None, None);
        let a = self.install_node(Node::Sock(a), "socket:", ty)?;
        let b = self.install_node(Node::Sock(b), "socket:", ty)?;
        Ok((a, b))
    }

    fn sock_type(ty: u64) -> Result<u32, i64> {
        match (ty & 0xf) as u32 {
            t @ (crate::ipc::SOCK_STREAM | crate::ipc::SOCK_DGRAM | crate::ipc::SOCK_SEQPACKET) => Ok(t),
            _ => Err(ESOCKTNOSUPPORT),
        }
    }

    pub fn sock(&mut self, fd: i64) -> Result<&mut Sock, i64> {
        match &mut self.fd_mut(fd)?.node {
            Node::Sock(s) => Ok(s),
            _ => Err(ENOTSOCK),
        }
    }

    /// `bind` to a name: "/guest/path" or "".
    pub fn bind(&mut self, fd: i64, name: &str) -> Result<(), i64> {
        let taken = self.sockets.borrow().get(name).is_some_and(|w| w.strong_count() > 0);
        if taken || (name.starts_with('/') && self.stat_path(name).is_ok()) {
            return Err(EADDRINUSE);
        }
        match self.sock(fd)? {
            Sock::Fresh { name: n @ None, .. } => {
                *n = Some(name.to_string());
                Ok(())
            }
            _ => Err(EINVAL),
        }
    }

    pub fn accept(&mut self, fd: i64, flags: u64) -> Result<(i64, Option<String>), i64> {
        let nb = self.fd(fd)?.flags & O_NONBLOCK != 0;
        let s = self.sock(fd)?.accept(nb)?;
        let peer = match &s {
            Sock::Connected { peer, .. } => peer.clone(),
            _ => None,
        };
        Ok((self.install_node(Node::Sock(s), "socket:", flags)?, peer))
    }

    /// Write to shared memory, honoring memfd seals.
    fn shm_write(s: &ShmRef, at: u64, data: &[u8]) -> Result<(), i64> {
        let mut s = s.borrow_mut();
        let grow = at as usize + data.len() > s.len();
        if s.seals & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0 || (grow && s.seals & F_SEAL_GROW != 0) {
            return Err(EPERM);
        }
        s.write_at(at as usize, data);
        Ok(())
    }

    /// `memfd_create(name, flags)`.
    /// Open generated contents (a `/proc` file) as a read-only file.
    pub fn open_bytes(&mut self, gpath: &str, data: &[u8], flags: u64) -> Result<i64, i64> {
        let s = Shm::new(0, "");
        s.borrow_mut().write_at(0, data);
        s.borrow_mut().seals = F_SEAL_SEAL | F_SEAL_WRITE | F_SEAL_GROW | F_SEAL_SHRINK;
        let node = Node::Shm(s, Rc::new(Cell::new(0)));
        self.install(Fd { node, path: gpath.into(), flags: 0, cloexec: flags & O_CLOEXEC != 0 }, 0)
    }

    pub fn memfd(&mut self, name: &str, flags: u64) -> Result<i64, i64> {
        const MFD_CLOEXEC: u64 = 1;
        const MFD_ALLOW_SEALING: u64 = 2;
        if flags & !(MFD_CLOEXEC | MFD_ALLOW_SEALING | 4) != 0 || name.len() > 249 {
            return Err(EINVAL);
        }
        let s = Shm::new(0, name);
        if flags & MFD_ALLOW_SEALING == 0 {
            s.borrow_mut().seals = F_SEAL_SEAL;
        }
        let node = Node::Shm(s, Rc::new(Cell::new(0)));
        self.install(Fd { node, path: format!("/memfd:{name} (deleted)"), flags: O_RDWR, cloexec: flags & MFD_CLOEXEC != 0 }, 0)
    }

    /// The shared memory behind `fd` (memfd or ashmem).
    pub fn shm(&self, fd: i64) -> Result<ShmRef, i64> {
        match &self.fd(fd)?.node {
            Node::Shm(s, _) => Ok(s.clone()),
            _ => Err(EINVAL),
        }
    }

    /// The binder process behind `fd`.
    pub fn binder(&self, fd: i64) -> Result<Rc<crate::binder::BinderFile>, i64> {
        match &self.fd(fd)?.node {
            Node::Binder(b) => Ok(b.clone()),
            _ => Err(EINVAL),
        }
    }

    pub fn is_binder(&self, fd: i64) -> bool {
        self.fd(fd).is_ok_and(|f| matches!(f.node, Node::Binder(_)))
    }

    pub fn is_shm(&self, fd: i64) -> bool {
        self.fd(fd).is_ok_and(|f| matches!(f.node, Node::Shm(..)))
    }

    /// `F_ADD_SEALS` / `F_GET_SEALS`.
    pub fn seals(&mut self, fd: i64, add: Option<u32>) -> Result<i64, i64> {
        let s = match &self.fd(fd)?.node {
            Node::Shm(s, _) if !self.fd(fd)?.path.starts_with("/dev/") => s.clone(),
            _ => return Err(EINVAL),
        };
        let mut s = s.borrow_mut();
        if let Some(add) = add {
            if s.seals & F_SEAL_SEAL != 0 {
                return Err(EPERM);
            }
            s.seals |= add & 0x1f;
        }
        Ok(s.seals as i64)
    }

    /// A copy of `fd` to send to another process (`SCM_RIGHTS`).
    pub fn share(&self, fd: i64) -> Result<Fd, i64> {
        Self::copy_fd(self.fd(fd)?, false)
    }

    /// Install a received descriptor.
    pub fn adopt(&mut self, mut f: Fd, cloexec: bool) -> Result<i64, i64> {
        f.cloexec = cloexec;
        self.install(f, 0)
    }

    /// `sendmsg` with descriptors attached.
    pub fn send_fds(&mut self, fd: i64, data: &[u8], fds: Vec<Fd>, dontwait: bool) -> Result<usize, i64> {
        let f = self.fd(fd)?;
        let nb = dontwait || f.flags & O_NONBLOCK != 0;
        match &f.node {
            Node::Sock(s) => s.send(data, fds, nb),
            _ => Err(ENOTSOCK),
        }
    }

    /// `recv`/`recvmsg`: bytes plus any descriptors that came with them.
    /// Other descriptors are read normally (peeking needs a socket).
    pub fn recv(&mut self, fd: i64, buf: &mut [u8], dontwait: bool, peek: bool) -> Result<(usize, Vec<Fd>), i64> {
        let f = self.fd(fd)?;
        let nb = dontwait || f.flags & O_NONBLOCK != 0;
        match &f.node {
            Node::Sock(s) => s.recv(buf, nb, peek),
            _ if peek => Err(ENOTSOCK),
            _ => self.read_ext(fd, buf, dontwait).map(|n| (n, Vec::new())),
        }
    }

    /// `FIONREAD`: bytes ready to read.
    pub fn pending(&mut self, fd: i64) -> Result<usize, i64> {
        match &mut self.fd_mut(fd)?.node {
            Node::Pipe(e) => Ok(e.pending()),
            Node::Sock(s) => Ok(s.pending()),
            Node::File(h) => {
                let pos = h.stream_position().map_err(|e| io_errno(&e))?;
                let len = h.metadata().map_err(|e| io_errno(&e))?.len();
                Ok(len.saturating_sub(pos) as usize)
            }
            Node::Shm(s, pos) => Ok((s.borrow().len() as u64).saturating_sub(pos.get()) as usize),
            Node::Dev(_) | Node::Stdin => Ok(0),
            _ => Err(ENOTTY),
        }
    }

    /// Read a whole guest file (used to load the dynamic linker).
    pub fn read_file(&self, gpath: &str) -> Result<Vec<u8>, i64> {
        fs::read(self.host(gpath, true)?).map_err(|e| io_errno(&e))
    }
}
