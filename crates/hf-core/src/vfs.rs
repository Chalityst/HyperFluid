//! Guest filesystem and file descriptor table.
//!
//! Guest paths are resolved against a host directory (the guest's `/`).
//! `..` can never climb above that root. A few device nodes are virtual:
//! `/dev/null`, `/dev/zero`, `/dev/urandom` and `/dev/random`.
//! Without a root, only the virtual devices exist.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::rc::Rc;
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
    pub const EEXIST: i64 = 17;
    pub const ENODEV: i64 = 19;
    pub const ENOTDIR: i64 = 20;
    pub const EISDIR: i64 = 21;
    pub const EINVAL: i64 = 22;
    pub const EMFILE: i64 = 24;
    pub const ENOTTY: i64 = 25;
    pub const ESPIPE: i64 = 29;
    pub const EPIPE: i64 = 32;
    pub const ENOSYS: i64 = 38;
    pub const ENOTEMPTY: i64 = 39;
    pub const ETIMEDOUT: i64 = 110;
    pub const ECHILD: i64 = 10;
    pub const ELOOP: i64 = 40;
    /// Internal, never returned to the guest: the call must wait (the
    /// process layer blocks the thread and retries the syscall later).
    pub const EBLOCK: i64 = 1 << 20;
}
use errno::*;

pub const AT_FDCWD: i64 = -100;
pub const O_ACCMODE: u64 = 3;
pub const O_CREAT: u64 = 0o100;
pub const O_EXCL: u64 = 0o200;
pub const O_TRUNC: u64 = 0o1000;
pub const O_APPEND: u64 = 0o2000;
pub const O_NONBLOCK: u64 = 0o4000;
pub const O_DIRECTORY: u64 = 0o40000;
pub const O_NOFOLLOW: u64 = 0o100000;
pub const O_CLOEXEC: u64 = 0o2000000;

pub const POLLIN: i16 = 1;
pub const POLLOUT: i16 = 4;
pub const POLLERR: i16 = 8;
pub const POLLHUP: i16 = 16;
pub const POLLNVAL: i16 = 32;

const S_IFIFO: u32 = 0o010000;
const S_IFCHR: u32 = 0o020000;
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;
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
}

/// Capacity of a pipe buffer, as on Linux.
pub const PIPE_CAP: usize = 64 * 1024;

/// A pipe's buffer, shared by its read and write ends (in any process).
#[derive(Default)]
pub struct Pipe {
    buf: VecDeque<u8>,
    readers: usize,
    writers: usize,
}

/// One end of a pipe. Copies (dup, fork) and drops (close, exit, exec with
/// O_CLOEXEC) keep the reader/writer counts that give EOF and EPIPE.
pub struct PipeEnd {
    pipe: Rc<RefCell<Pipe>>,
    write: bool,
}

impl PipeEnd {
    fn new(pipe: &Rc<RefCell<Pipe>>, write: bool) -> Self {
        let mut p = pipe.borrow_mut();
        if write {
            p.writers += 1;
        } else {
            p.readers += 1;
        }
        Self { pipe: pipe.clone(), write }
    }
}

impl Clone for PipeEnd {
    fn clone(&self) -> Self {
        Self::new(&self.pipe, self.write)
    }
}

/// What a blocked thread waits for on a pipe: data (or EOF) to read, or room
/// (or no readers left) to write.
#[derive(Clone)]
pub struct PipeWait {
    pipe: Rc<RefCell<Pipe>>,
    write: bool,
}

impl PipeWait {
    pub fn ready(&self) -> bool {
        let p = self.pipe.borrow();
        if self.write {
            p.readers == 0 || p.buf.len() < PIPE_CAP
        } else {
            p.writers == 0 || !p.buf.is_empty()
        }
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
    }
}

pub enum Node {
    Stdin,
    Stdout,
    Stderr,
    Dev(Dev),
    Pipe(PipeEnd),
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
        "/dev/urandom" | "/dev/random" => Some(Dev::Random),
        _ => None,
    }
}

pub enum WriteTo<'a> {
    /// Bytes for the process's stdout/stderr sink.
    Out(&'a [u8]),
    Done(i64),
}

impl Vfs {
    pub fn new(root: Option<PathBuf>) -> Self {
        let stdio = |node, path: &str| Some(Fd { node, path: path.into(), flags: 0, cloexec: false });
        Self {
            root,
            cwd: "/".into(),
            fds: vec![stdio(Node::Stdin, ""), stdio(Node::Stdout, ""), stdio(Node::Stderr, "")],
            rng: 0x2545_f491_4f6c_dd1d,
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
            let host = self.map(&done.join("/"))?;
            let Ok(md) = fs::symlink_metadata(&host) else { continue };
            if !is_link(&md) {
                continue;
            }
            hops += 1;
            if hops > MAX_HOPS {
                return Err(ELOOP);
            }
            let target = fs::read_link(&host).map_err(|e| io_errno(&e))?;
            let target = target.to_string_lossy().replace('\\', "/");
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
            Node::File(h) => Node::File(h.try_clone().map_err(|e| io_errno(&e))?),
            Node::Dir(e, p) => Node::Dir(e.clone(), *p),
        };
        Ok(Fd { node, path: f.path.clone(), flags: f.flags, cloexec })
    }

    /// The descriptor table a `fork`ed child inherits.
    pub fn fork(&self) -> Result<Vfs, i64> {
        let fds = self.fds.iter().map(|f| f.as_ref().map(|f| Self::copy_fd(f, f.cloexec)).transpose()).collect::<Result<_, _>>()?;
        Ok(Vfs { root: self.root.clone(), cwd: self.cwd.clone(), fds, rng: self.rng ^ 0x9e37_79b9 })
    }

    /// Close every descriptor marked close-on-exec (at `execve`).
    pub fn close_on_exec(&mut self) {
        for f in &mut self.fds {
            if f.as_ref().is_some_and(|f| f.cloexec) {
                *f = None;
            }
        }
    }

    /// `poll` readiness of `fd` for `events` (POLLERR/POLLHUP/POLLNVAL are
    /// always reported). Files and devices are always ready.
    pub fn poll(&self, fd: i64, events: i16) -> i16 {
        let Ok(f) = self.fd(fd) else { return POLLNVAL };
        let r = match &f.node {
            Node::Pipe(e) => {
                let p = e.pipe.borrow();
                if e.write {
                    if p.readers == 0 {
                        POLLERR
                    } else if p.buf.len() < PIPE_CAP {
                        POLLOUT
                    } else {
                        0
                    }
                } else {
                    (if p.buf.is_empty() { 0 } else { POLLIN }) | (if p.writers == 0 { POLLHUP } else { 0 })
                }
            }
            Node::Stdin => POLLIN, // at EOF
            Node::Stdout | Node::Stderr => POLLOUT,
            _ => POLLIN | POLLOUT,
        };
        r & (events | POLLERR | POLLHUP | POLLNVAL)
    }

    /// The pipe a blocking call on `fd` waits for.
    pub fn wait_on(&self, fd: i64) -> Option<PipeWait> {
        match &self.fd(fd).ok()?.node {
            Node::Pipe(e) => Some(PipeWait { pipe: e.pipe.clone(), write: e.write }),
            _ => None,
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
        let p = Rc::new(RefCell::new(Pipe::default()));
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
        let rng = &mut self.rng;
        let f = usize::try_from(fd).ok().and_then(|i| self.fds.get_mut(i)).and_then(|f| f.as_mut()).ok_or(EBADF)?;
        if f.flags & O_ACCMODE == 1 {
            return Err(EBADF);
        }
        match &mut f.node {
            Node::Stdin => Ok(0), // no input attached yet: EOF
            Node::Stdout | Node::Stderr => Err(EBADF),
            Node::Dev(Dev::Null) => Ok(0),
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
            Node::Pipe(e) => {
                let mut p = e.pipe.borrow_mut();
                if p.buf.is_empty() {
                    return if p.writers == 0 || buf.is_empty() {
                        Ok(0)
                    } else if f.flags & O_NONBLOCK != 0 {
                        Err(EAGAIN)
                    } else {
                        Err(EBLOCK)
                    };
                }
                let n = buf.len().min(p.buf.len());
                for (d, s) in buf.iter_mut().zip(p.buf.drain(..n)) {
                    *d = s;
                }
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
            Node::Dir(..) => Err(EISDIR),
            _ => Err(ESPIPE),
        }
    }

    pub fn write<'a>(&mut self, fd: i64, data: &'a [u8]) -> Result<WriteTo<'a>, i64> {
        let f = self.fd_mut(fd)?;
        if f.flags & O_ACCMODE == 0 && matches!(f.node, Node::File(_) | Node::Dev(_)) {
            return Err(EBADF);
        }
        match &mut f.node {
            Node::Stdout | Node::Stderr => Ok(WriteTo::Out(data)),
            Node::Stdin | Node::Dir(..) => Err(EBADF),
            Node::Dev(_) => Ok(WriteTo::Done(data.len() as i64)),
            Node::Pipe(e) if !e.write => Err(EBADF),
            Node::Pipe(e) => {
                let mut p = e.pipe.borrow_mut();
                if p.readers == 0 {
                    return Err(EPIPE);
                }
                let space = PIPE_CAP - p.buf.len();
                if space == 0 {
                    return Err(if f.flags & O_NONBLOCK != 0 { EAGAIN } else { EBLOCK });
                }
                let n = space.min(data.len());
                p.buf.extend(&data[..n]);
                Ok(WriteTo::Done(n as i64))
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
            Node::Dev(_) => Ok(0),
            _ => Err(ESPIPE),
        }
    }

    pub fn ftruncate(&mut self, fd: i64, len: u64) -> Result<(), i64> {
        match &mut self.fd_mut(fd)?.node {
            Node::File(h) => h.set_len(len).map_err(|e| io_errno(&e)),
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
        if device(&real).is_some() {
            return Ok(Stat { ino: ino(&real), mode: S_IFCHR | 0o666, size: 0, mtime: 0, rdev: 0x103 });
        }
        Self::stat_host(&real, &self.map(&real)?)
    }

    /// `lstat`: like [`Vfs::stat_path`], but a final symlink is reported itself.
    pub fn lstat_path(&self, gpath: &str) -> Result<Stat, i64> {
        let real = self.walk(gpath, false)?;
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
        let host = self.host(gpath, false)?;
        let md = fs::symlink_metadata(&host).map_err(|e| io_errno(&e))?;
        if !is_link(&md) {
            return Err(EINVAL);
        }
        let t = fs::read_link(&host).map_err(|e| io_errno(&e))?;
        Ok(t.to_string_lossy().replace('\\', "/"))
    }

    /// Create a symlink at `gpath` pointing to `target` (interpreted in the guest).
    pub fn symlink(&self, target: &str, gpath: &str) -> Result<(), i64> {
        let host = self.host(gpath, false)?;
        if fs::symlink_metadata(&host).is_ok() {
            return Err(EEXIST);
        }
        #[cfg(unix)]
        let r = std::os::unix::fs::symlink(target, &host);
        // Windows needs Developer Mode (or admin) for symlinks: EPERM otherwise.
        #[cfg(windows)]
        let r = std::os::windows::fs::symlink_file(target.replace('/', "\\"), &host);
        r.map_err(|e| if e.kind() == ErrorKind::PermissionDenied { EPERM } else { io_errno(&e) })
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
            Node::Stdin | Node::Stdout | Node::Stderr => {
                Ok(Stat { ino: 3 + fd as u64, mode: S_IFCHR | 0o620, size: 0, mtime: 0, rdev: 0x8800 })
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

    /// Read a whole guest file (used to load the dynamic linker).
    pub fn read_file(&self, gpath: &str) -> Result<Vec<u8>, i64> {
        fs::read(self.host(gpath, true)?).map_err(|e| io_errno(&e))
    }
}
