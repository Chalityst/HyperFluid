//! System calls that later Android releases use on top of those Android 14
//! needs. What isn't here answers ENOSYS, as on a kernel without it.

use super::*;
use crate::ipc::EventFd;
use std::rc::Rc;

const TIMES: u64 = 153;
const SENDFILE: u64 = 71;
const TRUNCATE: u64 = 45;
const FALLOCATE: u64 = 47;
const PREADV: u64 = 69;
const PWRITEV: u64 = 70;
const SYNC: u64 = 81;
const UTIMENSAT: u64 = 88;
const CLOCK_SETTIME: u64 = 112;
const SYSLOG: u64 = 116;
const SCHED_SETAFFINITY: u64 = 122;
const SETHOSTNAME: u64 = 161;
const SETDOMAINNAME: u64 = 162;
const GETCPU: u64 = 168;
const SETTIMEOFDAY: u64 = 170;
const READAHEAD: u64 = 213;
const FADVISE64: u64 = 223;
const MSYNC: u64 = 227;
const MLOCK: u64 = 228;
const MUNLOCK: u64 = 229;
const MLOCKALL: u64 = 230;
const MUNLOCKALL: u64 = 231;
const MINCORE: u64 = 232;
const PROCESS_VM_READV: u64 = 270;
const SCHED_SETATTR: u64 = 274;
const SCHED_GETATTR: u64 = 275;
const MLOCK2: u64 = 284;
const COPY_FILE_RANGE: u64 = 285;
const PIDFD_SEND_SIGNAL: u64 = 424;
const PIDFD_OPEN: u64 = 434;
const CLOSE_RANGE: u64 = 436;
const OPENAT2: u64 = 437;
const PIDFD_GETFD: u64 = 438;
const PROCESS_MADVISE: u64 = 440;
const PROCESS_MRELEASE: u64 = 448;

/// Most one call copies between files; the caller asks again for more.
const COPY: u64 = 1 << 20;

impl Process {
    pub(super) fn more(&mut self, n: u64, a: [u64; 6], out: &mut dyn Write) -> Flow {
        let fd = a[0] as i32 as i64;
        let r = match n {
            // Accepted, and not kept: the clock follows the host's.
            CLOCK_SETTIME | SETTIMEOFDAY => Ok(0),
            SETHOSTNAME | SETDOMAINNAME | SYNC => Ok(0),
            // Nothing is ever paged out, so all memory is as good as locked.
            MLOCK | MUNLOCK | MLOCK2 if a[1] != 0 && !self.m.mem.is_mapped(a[0] & !(PAGE - 1), page_up(a[1].saturating_add(a[0] % PAGE).min(1 << 47))) => Err(ENOMEM),
            MLOCK | MUNLOCK | MLOCK2 | MLOCKALL | MUNLOCKALL => Ok(0),
            // (Shared file mappings are the file's own pages.)
            MSYNC => Ok(0),
            FADVISE64 | READAHEAD => self.vfs.fd(fd).map(|_| 0),
            SCHED_SETAFFINITY | SCHED_SETATTR => Ok(0),
            SCHED_GETATTR => {
                // struct sched_attr: size, then SCHED_OTHER and zeros.
                let mut b = [0u8; 48];
                b[0] = 48;
                if a[2] < 48 { Err(EINVAL) } else { self.write_bytes(a[1], &b).map(|_| 0) }
            }
            GETCPU => a[..2].iter().filter(|&&p| p != 0).try_for_each(|&p| self.write_bytes(p, &[0; 4])).map(|_| 0),
            TIMES => {
                let own = (self.instructions() * NS_PER_INSN / 10_000_000).to_le_bytes();
                let t = if a[0] == 0 { Ok(()) } else { self.write_bytes(a[0], &[&own[..], &[0; 24]].concat()) };
                t.map(|_| (self.clock.get() / 10_000_000) as i64)
            }
            // The kernel log: always empty.
            SYSLOG => match a[0] {
                0 | 1 | 3..=9 => Ok(0),
                10 => Ok(1 << 18), // SYSLOG_ACTION_SIZE_BUFFER
                2 => Err(EAGAIN),
                _ => Err(EINVAL),
            },
            MINCORE => {
                let len = page_up(a[1].min(1 << 40));
                if a[0] % PAGE != 0 {
                    Err(EINVAL)
                } else if !self.m.mem.is_mapped(a[0], len) {
                    Err(ENOMEM)
                } else {
                    self.write_bytes(a[2], &vec![1; (len / PAGE) as usize]).map(|_| 0)
                }
            }
            TRUNCATE => self.truncate(a[0], a[1]),
            FALLOCATE => self.fallocate(fd, a[1], a[2], a[3]),
            UTIMENSAT => self.utimensat(fd, a),
            PREADV | PWRITEV => self.vectored(n == PWRITEV, fd, a),
            SENDFILE => return self.sendfile(a, out),
            COPY_FILE_RANGE => self.copy_file_range(a, out),
            nr::STATX => self.statx(a),
            OPENAT2 => return self.openat2(a, out),
            CLOSE_RANGE => self.close_range(a),
            PROCESS_VM_READV => self.process_vm_readv(a),
            PIDFD_OPEN => self.pidfd_open(a),
            PIDFD_SEND_SIGNAL => match self.pidfd(fd) {
                Ok(pid) => return self.signal(pid, None, a[1] as usize),
                Err(e) => Err(e),
            },
            PIDFD_GETFD => self.pidfd_getfd(a),
            // Advice about memory (cold, to page out): nothing to do, all done.
            PROCESS_MADVISE => self
                .pidfd(fd)
                .and_then(|pid| self.alive(pid))
                .and_then(|_| self.iovecs(a[1], a[2]))
                .map(|v| v.iter().fold(0i64, |s, (_, len)| s.saturating_add(*len as i64))),
            // A dying process's memory goes with it.
            PROCESS_MRELEASE => self.pidfd(fd).and_then(|pid| if self.alive(pid).is_ok() { Err(EINVAL) } else { Err(ESRCH) }),
            _ => Err(ENOSYS),
        };
        Flow::Ret(r.unwrap_or_else(|e| -e))
    }

    /// Is `pid` a process that hasn't ended?
    fn alive(&self, pid: u64) -> Result<(), i64> {
        let live = (pid == self.pid && self.ended.is_none()) || self.procs.iter().any(|p| p.pid == pid && p.ended.is_none());
        if live { Ok(()) } else { Err(ESRCH) }
    }

    // ------------------------------------------------------------ pidfds

    fn pidfd_open(&mut self, a: [u64; 6]) -> Result<i64, i64> {
        const PIDFD_NONBLOCK: u64 = crate::vfs::O_NONBLOCK;
        let pid = a[0] as i32;
        if pid <= 0 || a[1] & !PIDFD_NONBLOCK != 0 {
            return Err(EINVAL);
        }
        let pid = pid as u64;
        let ended = self.alive(pid).is_err();
        if ended && !self.procs.iter().any(|p| p.pid == pid) {
            // (A thread that doesn't lead its process: EINVAL, as on Linux.)
            let thread = self.threads.iter().any(|t| t.tid == pid) || self.procs.iter().any(|p| p.threads.iter().any(|t| t.tid == pid));
            return Err(if thread { EINVAL } else { ESRCH });
        }
        self.pidfds.retain(|_, w| w.strong_count() > 0);
        let end = match self.pidfds.get(&pid).and_then(|w| w.upgrade()) {
            Some(e) => e,
            None => {
                let e = EventFd::new(ended as u64, false);
                self.pidfds.insert(pid, Rc::downgrade(&e));
                e
            }
        };
        self.vfs.pidfd(pid, end, a[1])
    }

    /// Process `pid` has ended: its descriptors become readable.
    pub(super) fn pidfd_ended(&mut self, pid: u64) {
        if let Some(e) = self.pidfds.remove(&pid).and_then(|w| w.upgrade()) {
            let _ = e.borrow_mut().write(&1u64.to_le_bytes(), true);
        }
    }

    /// The process a pidfd is for.
    pub(super) fn pidfd(&self, fd: i64) -> Result<u64, i64> {
        match &self.vfs.fd(fd)?.node {
            crate::vfs::Node::Pid(pid, _) => Ok(*pid),
            _ => Err(EBADF),
        }
    }

    fn pidfd_getfd(&mut self, a: [u64; 6]) -> Result<i64, i64> {
        let pid = self.pidfd(a[0] as i32 as i64)?;
        self.alive(pid)?;
        let theirs = a[1] as i32 as i64;
        let f = match self.procs.iter().find(|p| p.pid == pid) {
            Some(p) => p.vfs.share(theirs),
            None => self.vfs.share(theirs),
        }?;
        self.vfs.adopt(f, true)
    }

    fn process_vm_readv(&mut self, a: [u64; 6]) -> Result<i64, i64> {
        let pid = a[0] as i32 as u64;
        self.alive(pid)?;
        self.may_inspect(pid)?;
        let (local, remote) = (self.iovecs(a[1], a[2])?, self.iovecs(a[3], a[4])?);
        let mut room = local.iter().fold(0u64, |s, (_, n)| s.saturating_add(*n)).min(1 << 24);
        // Read up to the first page that can't be.
        let mut data = Vec::new();
        'all: for (mut at, mut len) in remote {
            while len > 0 && room > 0 {
                let n = len.min(room).min(PAGE - at % PAGE);
                let b = match self.procs.iter().find(|p| p.pid == pid) {
                    Some(p) => p.m.mem.read_bytes(at, n as usize).map_err(|_| EFAULT),
                    None => self.read_bytes(at, n),
                };
                match b {
                    Ok(b) => data.extend(b),
                    Err(e) if data.is_empty() => return Err(e),
                    Err(_) => break 'all,
                }
                (at, len, room) = (at.wrapping_add(n), len - n, room - n);
            }
        }
        let mut rest = &data[..];
        for (at, len) in local {
            let (now, later) = rest.split_at(rest.len().min(len as usize));
            self.write_bytes(at, now)?;
            rest = later;
        }
        Ok(data.len() as i64)
    }

    // ------------------------------------------------------------- files

    /// `stat` of `path` from directory `fd`, for newfstatat and statx.
    pub(super) fn stat_at(&self, fd: i64, path: &str, flags: u64) -> Result<crate::vfs::Stat, i64> {
        const AT_EMPTY_PATH: u64 = 0x1000;
        const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
        if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
            return self.vfs.fstat(fd);
        }
        let g = self.vfs.resolve(fd, path)?;
        // `/proc/self/fd/N` leads to the open file itself, also when that has
        // no path (Android's native zygote checks its socket this way).
        if flags & AT_SYMLINK_NOFOLLOW == 0 && self.proc_link(&g).is_some() {
            if let Some(n) = g.rsplit_once("/fd/").and_then(|(_, n)| n.parse().ok()) {
                return self.vfs.fstat(n).map_err(|_| ENOENT);
            }
        }
        if self.proc_dir(&g).is_some() {
            Ok(crate::vfs::Vfs::dir_stat(&g))
        } else if g.starts_with("/proc/") && self.proc_file(&g).is_some() {
            Ok(crate::vfs::Vfs::file_stat(&g))
        } else if flags & AT_SYMLINK_NOFOLLOW != 0 && self.proc_link(&g).is_none() {
            self.vfs.lstat_path(&g)
        } else {
            self.vfs.stat_path(&self.exe_path(g))
        }
    }

    /// `statx(dirfd, path, flags, mask, buf)`.
    fn statx(&mut self, a: [u64; 6]) -> Result<i64, i64> {
        const STATX_BASIC_STATS: u32 = 0x7ff;
        let path = if a[1] == 0 { String::new() } else { self.read_cstr(a[1])? };
        let st = self.stat_at(a[0] as i32 as i64, &path, a[2])?;
        let mut b = [0u8; 256];
        let mut put = |off: usize, v: &[u8]| b[off..off + v.len()].copy_from_slice(v);
        put(0, &STATX_BASIC_STATS.to_le_bytes());
        put(4, &4096u32.to_le_bytes()); // stx_blksize
        put(16, &1u32.to_le_bytes()); // stx_nlink
        put(20, &st.uid.to_le_bytes());
        put(24, &st.gid.to_le_bytes());
        put(28, &(st.mode as u16).to_le_bytes());
        put(32, &st.ino.to_le_bytes());
        put(40, &st.size.to_le_bytes());
        put(48, &st.size.div_ceil(512).to_le_bytes()); // stx_blocks
        for off in [64, 96, 112] {
            put(off, &st.mtime.to_le_bytes()); // atime, ctime, mtime (no btime)
        }
        // Device numbers, split as Linux encodes them in `st_rdev`.
        put(128, &((st.rdev >> 8 & 0xfff) as u32).to_le_bytes());
        put(132, &((st.rdev & 0xff | st.rdev >> 12 & 0xfff00) as u32).to_le_bytes());
        put(140, &1u32.to_le_bytes()); // stx_dev_minor (st_dev is 1)
        self.write_bytes(a[4], &b).map(|_| 0)
    }

    /// `openat2(dirfd, path, how, size)`.
    fn openat2(&mut self, a: [u64; 6], out: &mut dyn Write) -> Flow {
        if a[3] < 24 {
            return Flow::Ret(-EINVAL);
        }
        let how: Vec<u64> = match self.read_bytes(a[2], 24) {
            Ok(b) => b.chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect(),
            Err(e) => return Flow::Ret(-e),
        };
        if how[2] != 0 {
            // Limits on how the path resolves aren't kept: say so, and the
            // caller checks by itself, instead of trusting this.
            return Flow::Ret(-ENOSYS);
        }
        let flags = if self.x64() { crate::x86abi::flags_in(how[0]) } else { how[0] };
        self.dispatch(nr::OPENAT, [a[0], a[1], flags, how[1], 0, 0], out)
    }

    fn close_range(&mut self, a: [u64; 6]) -> Result<i64, i64> {
        const CLOSE_RANGE_UNSHARE: u64 = 2;
        const CLOSE_RANGE_CLOEXEC: u64 = 4;
        let (first, last) = (a[0] as u32 as usize, a[1] as u32 as usize);
        if first > last || a[2] & !(CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC) != 0 {
            return Err(EINVAL);
        }
        for k in self.vfs.open_fds().into_iter().filter(|k| (first..=last).contains(k)) {
            if a[2] & CLOSE_RANGE_CLOEXEC != 0 {
                self.vfs.set_cloexec(k as i64, true)?;
            } else {
                self.vfs.close(k as i64)?;
            }
        }
        Ok(0)
    }

    fn truncate(&mut self, path: u64, len: u64) -> Result<i64, i64> {
        const O_WRONLY: u64 = 1;
        let path = self.read_cstr(path)?;
        let fd = self.vfs.open(AT_FDCWD, &path, O_WRONLY)?;
        let r = self.vfs.ftruncate(fd, len);
        self.vfs.close(fd)?;
        r.map(|_| 0)
    }

    fn fallocate(&mut self, fd: i64, mode: u64, off: u64, len: u64) -> Result<i64, i64> {
        const KEEP_SIZE: u64 = 1;
        const PUNCH_HOLE: u64 = 2;
        const ZERO_RANGE: u64 = 0x10;
        if len == 0 || off.checked_add(len).is_none_or(|e| e > i64::MAX as u64) {
            return Err(EINVAL);
        }
        let end = off + len;
        let size = self.vfs.fstat(fd)?.size;
        if mode & !(KEEP_SIZE | PUNCH_HOLE | ZERO_RANGE) != 0 || (mode & PUNCH_HOLE != 0 && mode & KEEP_SIZE == 0) {
            return Err(EOPNOTSUPP);
        }
        if mode & (PUNCH_HOLE | ZERO_RANGE) != 0 {
            let mut at = off;
            while at < end.min(size) {
                let n = (end.min(size) - at).min(COPY);
                self.vfs.pwrite(fd, &vec![0; n as usize], at)?;
                at += n;
            }
        }
        if mode & KEEP_SIZE == 0 && end > size {
            self.vfs.ftruncate(fd, end)?;
        }
        Ok(0)
    }

    /// `utimensat`: files keep the modification time given.
    fn utimensat(&mut self, fd: i64, a: [u64; 6]) -> Result<i64, i64> {
        const UTIME_NOW: u64 = 0x3fff_ffff;
        const UTIME_OMIT: u64 = 0x3fff_fffe;
        let g = if a[1] == 0 { self.vfs.fd(fd)?.path.clone() } else { self.vfs.resolve(fd, &self.read_cstr(a[1])?)? };
        if a[1] != 0 {
            self.vfs.lstat_path(&g)?;
        }
        let (s, ns) = if a[2] == 0 {
            (0, UTIME_NOW)
        } else {
            let b = self.read_bytes(a[2] + 16, 16)?;
            (u64::from_le_bytes(b[..8].try_into().unwrap()), u64::from_le_bytes(b[8..].try_into().unwrap()))
        };
        let when = match ns {
            UTIME_OMIT => return Ok(0),
            UTIME_NOW => std::time::Duration::from_nanos(self.clock_ns(0)),
            _ if ns >= 1_000_000_000 || s > 1 << 34 => return Err(EINVAL),
            _ => std::time::Duration::new(s, ns as u32),
        };
        if read_only_fs(&g) {
            return Err(EROFS);
        }
        self.vfs.set_mtime(&g, when);
        Ok(0)
    }

    /// `preadv` and `pwritev`.
    fn vectored(&mut self, write: bool, fd: i64, a: [u64; 6]) -> Result<i64, i64> {
        let mut at = a[3];
        for (base, len) in self.iovecs(a[1], a[2])? {
            let n = if write {
                let b = self.read_bytes(base, len)?;
                self.vfs.pwrite(fd, &b, at)?
            } else {
                let mut b = vec![0; len.min(1 << 24) as usize];
                let n = self.vfs.pread(fd, &mut b, at)?;
                self.write_bytes(base, &b[..n])?;
                n
            };
            at += n as u64;
            if (n as u64) < len {
                break;
            }
        }
        Ok((at - a[3]) as i64)
    }

    /// Where a copy starts: at `*p`, or at the descriptor's own position.
    fn copy_from(&mut self, fd: i64, p: u64) -> Result<u64, i64> {
        if p != 0 {
            self.m.mem.read(p, 3).map_err(|_| EFAULT)
        } else {
            self.vfs.lseek(fd, 0, 1).map_err(|e| if e == ESPIPE { EINVAL } else { e })
        }
    }

    /// `sendfile(out, in, *offset, count)`.
    fn sendfile(&mut self, a: [u64; 6], out: &mut dyn Write) -> Flow {
        let (to, from) = (a[0] as i32 as i64, a[1] as i32 as i64);
        let res = self.copy_from(from, a[2]).and_then(|at| {
            let mut b = vec![0; a[3].min(COPY) as usize];
            let n = self.vfs.pread(from, &mut b, at).map_err(|e| if e == ESPIPE { EINVAL } else { e })?;
            b.truncate(n);
            Ok((at, b))
        });
        let (at, b) = match res {
            Ok(v) => v,
            Err(e) => return Flow::Ret(-e),
        };
        if b.is_empty() {
            return Flow::Ret(0);
        }
        let w = self.write_out(a[0], &b, out);
        if w > 0 {
            let end = at + w as u64;
            let kept = if a[2] != 0 { self.write_bytes(a[2], &end.to_le_bytes()) } else { self.vfs.lseek(from, end as i64, 0).map(|_| ()) };
            if let Err(e) = kept {
                return Flow::Ret(-e);
            }
        }
        self.io_result(to, w, 0, true)
    }

    /// `copy_file_range(in, *off_in, out, *off_out, len, flags)`.
    fn copy_file_range(&mut self, a: [u64; 6], out: &mut dyn Write) -> Result<i64, i64> {
        let (from, to) = (a[0] as i32 as i64, a[2] as i32 as i64);
        if a[5] != 0 {
            return Err(EINVAL);
        }
        let (r_at, w_at) = (self.copy_from(from, a[1])?, self.copy_from(to, a[3])?);
        let mut b = vec![0; a[4].min(COPY) as usize];
        let n = self.vfs.pread(from, &mut b, r_at).map_err(|e| if e == ESPIPE { EINVAL } else { e })?;
        if n == 0 {
            return Ok(0);
        }
        // (At its own position a write honours O_APPEND.)
        let w = if a[3] != 0 { self.vfs.pwrite(to, &b[..n], w_at)? as i64 } else { self.write_out(a[2], &b[..n], out) };
        if w < 0 {
            return Err(-w);
        }
        if a[3] != 0 {
            self.write_bytes(a[3], &(w_at + w as u64).to_le_bytes())?;
        }
        if a[1] != 0 {
            self.write_bytes(a[1], &(r_at + w as u64).to_le_bytes())?;
        } else {
            self.vfs.lseek(from, (r_at + w as u64) as i64, 0)?;
        }
        Ok(w)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUF: u64 = 0x40_8000;

    fn process() -> Process {
        Process::from_machine(crate::boot_raw(0x40_0000, 1 << 20, &[0; 16]).unwrap(), 0x40_0010)
    }

    fn call(p: &mut Process, n: u64, a: &[u64]) -> i64 {
        let mut args = [0; 6];
        args[..a.len()].copy_from_slice(a);
        match p.dispatch(n, args, &mut Vec::new()) {
            Flow::Ret(v) => v,
            _ => panic!("syscall {n} didn't return"),
        }
    }

    fn file(p: &mut Process, name: &str, data: &[u8]) -> u64 {
        p.write_bytes(BUF, format!("{name}\0").as_bytes()).unwrap();
        let fd = call(p, nr::MEMFD_CREATE, &[BUF, 0]);
        p.vfs.pwrite(fd, data, 0).unwrap();
        fd as u64
    }

    #[test]
    fn a_pidfd_follows_its_process() {
        let mut p = process();
        let Flow::Ret(child) = p.fork([17, 0, 0, 0, 0, 0]) else { panic!("fork") };
        let fd = call(&mut p, PIDFD_OPEN, &[child as u64, 0]);
        assert!(fd >= 0);
        assert!(p.vfs.fd(fd).unwrap().cloexec);
        assert_eq!(p.vfs.poll(fd, crate::ipc::POLLIN), 0);
        assert_eq!(call(&mut p, PIDFD_SEND_SIGNAL, &[fd as u64, 0, 0, 0]), 0);
        assert_eq!(call(&mut p, PROCESS_MRELEASE, &[fd as u64, 0]), -EINVAL);
        // The child has no descriptor by the number of a file made since.
        let mine = file(&mut p, "x", b"abc");
        assert_eq!(call(&mut p, PIDFD_GETFD, &[fd as u64, mine, 0]), -EBADF);
        assert!(call(&mut p, PIDFD_GETFD, &[fd as u64, 1, 0]) > mine as i64);
        // waitid(P_PIDFD, WNOHANG | WEXITED): not yet; then it is killed.
        assert_eq!(call(&mut p, nr::WAITID, &[3, fd as u64, BUF, 5]), 0);
        assert_eq!(p.read_u32(BUF + 16), Ok(0));
        assert_eq!(call(&mut p, PIDFD_SEND_SIGNAL, &[fd as u64, 9, 0, 0]), 0);
        assert_eq!(p.vfs.poll(fd, crate::ipc::POLLIN), crate::ipc::POLLIN);
        assert_eq!(call(&mut p, PIDFD_SEND_SIGNAL, &[fd as u64, 9, 0, 0]), -ESRCH);
        assert_eq!(call(&mut p, nr::WAITID, &[3, fd as u64, BUF, 5]), 0);
        assert_eq!(p.read_u32(BUF + 16), Ok(child as u32));
        assert_eq!(call(&mut p, PIDFD_OPEN, &[child as u64, 0]), -ESRCH);
        assert_eq!(call(&mut p, PIDFD_OPEN, &[0, 0]), -EINVAL);
        assert_eq!(call(&mut p, PIDFD_SEND_SIGNAL, &[mine, 0, 0, 0]), -EBADF);
    }

    #[test]
    fn files_are_copied_and_sized() {
        let mut p = process();
        let (from, to) = (file(&mut p, "a", b"0123456789"), file(&mut p, "b", b""));
        assert_eq!(call(&mut p, nr::LSEEK, &[from, 2, 0]), 2);
        assert_eq!(call(&mut p, SENDFILE, &[to, from, 0, 3]), 3);
        assert_eq!(call(&mut p, nr::LSEEK, &[from, 0, 1]), 5);
        p.write_bytes(BUF, &7u64.to_le_bytes()).unwrap();
        assert_eq!(call(&mut p, COPY_FILE_RANGE, &[from, BUF, to, 0, 100, 0]), 3);
        assert_eq!(p.m.mem.read(BUF, 3), Ok(10));
        assert_eq!(call(&mut p, COPY_FILE_RANGE, &[from, BUF, to, 0, 100, 0]), 0);
        let mut b = [0; 16];
        assert_eq!(p.vfs.pread(to as i64, &mut b, 0), Ok(6));
        assert_eq!(&b[..6], b"234789");
        // fallocate: grow, keep the size, make a hole.
        assert_eq!(call(&mut p, FALLOCATE, &[to, 0, 0, 100]), 0);
        assert_eq!(p.vfs.fstat(to as i64).unwrap().size, 100);
        assert_eq!(call(&mut p, FALLOCATE, &[to, 1, 0, 200]), 0);
        assert_eq!(p.vfs.fstat(to as i64).unwrap().size, 100);
        assert_eq!(call(&mut p, FALLOCATE, &[to, 3, 1, 2]), 0);
        assert_eq!(p.vfs.pread(to as i64, &mut b, 0), Ok(16));
        assert_eq!(&b[..6], &[b'2', 0, 0, b'7', b'8', b'9']);
        assert_eq!(call(&mut p, FALLOCATE, &[to, 2, 0, 1]), -EOPNOTSUPP);
        // statx of the descriptor.
        p.write_bytes(BUF, &[0]).unwrap();
        assert_eq!(call(&mut p, nr::STATX, &[to, BUF, 0x1000, 0x7ff, BUF + 64]), 0);
        assert_eq!(p.m.mem.read(BUF + 64 + 40, 3), Ok(100));
        assert_eq!(p.read_u32(BUF + 64 + 28).unwrap() >> 12 & 15, 8, "a regular file");
        // close_range: mark, then close.
        assert_eq!(call(&mut p, CLOSE_RANGE, &[from, u32::MAX as u64, 4]), 0);
        assert!(p.vfs.fd(to as i64).unwrap().cloexec);
        assert_eq!(call(&mut p, CLOSE_RANGE, &[to, to, 0]), 0);
        assert!(p.vfs.fd(to as i64).is_err() && p.vfs.fd(from as i64).is_ok());
    }

    #[test]
    fn memory_of_another_process() {
        let mut p = process();
        p.write_bytes(BUF, b"before").unwrap();
        let Flow::Ret(child) = p.fork([17, 0, 0, 0, 0, 0]) else { panic!("fork") };
        p.write_bytes(BUF, b"after ").unwrap();
        let v = [BUF + 64, 6, BUF, 6].iter().flat_map(|v: &u64| v.to_le_bytes()).collect::<Vec<_>>();
        p.write_bytes(BUF + 128, &v).unwrap();
        assert_eq!(call(&mut p, PROCESS_VM_READV, &[child as u64, BUF + 128, 1, BUF + 144, 1, 0]), 6);
        assert_eq!(p.read_bytes(BUF + 64, 6).unwrap(), b"before");
        assert_eq!(call(&mut p, PROCESS_VM_READV, &[9999, BUF + 128, 1, BUF + 144, 1, 0]), -ESRCH);
        assert_eq!(call(&mut p, MINCORE, &[BUF, PAGE, BUF]), 0);
        assert_eq!(call(&mut p, MINCORE, &[1 << 40, PAGE, BUF]), -ENOMEM);
        assert_eq!(call(&mut p, 449, &[]), -ENOSYS, "futex_waitv is newer than this kernel");
    }
}
