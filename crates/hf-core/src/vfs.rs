//! Guest filesystem and file descriptor table.
//!
//! Guest paths are resolved against a host directory (the guest's `/`).
//! `..` can never climb above that root. A few device nodes are virtual:
//! `/dev/null`, `/dev/zero`, `/dev/urandom`, `/dev/random` and `/dev/hw_random`.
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
    pub const EROFS: i64 = 30;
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
    pub const EPROTO: i64 = 71;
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
/// How many descriptors a process can have (what Android's init asks for).
pub const MAX_FDS: usize = 32768;
/// (Without the O_DIRECTORY that comes with it.)
pub const O_TMPFILE: u64 = 0o20000000;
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

/// Which host file a handle is on, and how many names (hard links) that
/// file has. None: the host can't say.
fn file_id(f: &File) -> Option<((u64, u64), u64)> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetFileInformationByHandle(h: *mut std::ffi::c_void, info: *mut [u32; 13]) -> i32;
        }
        // BY_HANDLE_FILE_INFORMATION: 13 DWORDs; volume serial at 7, link
        // count at 10, file index (high, low) at 11.
        let mut i = [0u32; 13];
        // SAFETY: the handle is open and the buffer is the structure's size.
        let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle() as _, &mut i) } != 0;
        ok.then(|| ((i[7] as u64, (i[11] as u64) << 32 | i[12] as u64), i[10] as u64))
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt;
        f.metadata().ok().map(|m| ((m.dev(), m.ino()), m.nlink()))
    }
}

/// Open handles that can write, by host file (None: files the host
/// wouldn't identify).
type Writers = Rc<RefCell<HashMap<Option<(u64, u64)>, usize>>>;

/// One open file description that can write, counted in [`Writers`] until
/// its last descriptor is closed.
struct Writer(Writers, Option<(u64, u64)>, Option<(crate::watch::Hub, String)>);

impl Drop for Writer {
    fn drop(&mut self) {
        if let Some((hub, path)) = &self.2 {
            crate::watch::tell(hub, path, crate::watch::CLOSE_WRITE, 0);
        }
        let mut w = self.0.borrow_mut();
        if let Some(n) = w.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                w.remove(&self.1);
            }
        }
    }
}

/// An open host file. While any that can write is open, the file's `stat`
/// is not cached (see `Vfs::stats`): so writes need not look for it, by
/// whatever name (the file may be renamed while open) or process.
pub struct HostFile {
    file: File,
    // After `file`: dropped once the handle is closed.
    writer: Option<Rc<Writer>>,
    temp: Option<Rc<TempName>>,
}

/// How the name begins that an `O_TMPFILE` file has on the host.
const TEMP: &str = ".hf-tmpfile-";

/// The host path of an `O_TMPFILE` file. It goes with the last descriptor,
/// unless `linkat` has moved the file to a real name.
struct TempName(PathBuf);

impl Drop for TempName {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

impl HostFile {
    fn try_clone(&self) -> std::io::Result<HostFile> {
        Ok(HostFile { file: self.file.try_clone()?, writer: self.writer.clone(), temp: self.temp.clone() })
    }
}

impl std::ops::Deref for HostFile {
    type Target = File;
    fn deref(&self) -> &File {
        &self.file
    }
}

impl std::ops::DerefMut for HostFile {
    fn deref_mut(&mut self) -> &mut File {
        &mut self.file
    }
}

/// Is guest path `p` the directory `dir`, or under it?
fn under(p: &str, dir: &str) -> bool {
    p.strip_prefix(dir).is_some_and(|r| r.is_empty() || r.starts_with('/'))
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
    /// Where shared buffers come from (see [`Vfs::dma_buf`]).
    Heap,
}

pub enum Node {
    Stdin,
    Stdout,
    Stderr,
    Dev(Dev),
    Pipe(PipeEnd),
    Sock(Sock),
    Event(Rc<RefCell<EventFd>>),
    /// `/dev/tun`.
    Tun(Rc<crate::netlink::Tun>),
    /// `/dev/hvc5`, the virtual Bluetooth controller.
    Bt(crate::bt::Ref),
    /// `/dev/snd/*`.
    Snd(crate::snd::Ref),
    /// `/dev/fuse`.
    Fuse(crate::fuse::Ref),
    /// `/dev/fuse`.
    Watch(crate::watch::Ref),
    /// `/dev/input/event*`.
    Input(crate::input::Ref),
    /// `/dev/block/loop<n>`, or `/dev/loop-control`.
    Loop(Option<usize>),
    /// The device mapper's control file (None), or `/dev/block/dm-<n>`.
    Mapper(Option<usize>),
    Timer(Rc<RefCell<TimerFd>>),
    Signal(Rc<RefCell<crate::ipc::SignalFd>>),
    /// A BPF map, program or link (see [`crate::bpf`]).
    Bpf(crate::bpf::Obj),
    /// A process (`pidfd_open`), and what becomes readable when it ends.
    Pid(u64, Rc<RefCell<EventFd>>),
    /// A cgroup's `cgroup.procs` or `tasks` open for writing: each pid
    /// written (0: the writer) joins the group (hierarchy, group, writer).
    CgroupProcs(&'static str, String, u64),
    /// A raw internet socket, or one of a family not served (family, type):
    /// it can be bound and configured, never connected, and carries
    /// netfilter's table interface.
    Inet(u32, u32),
    /// UDP, or TCP to another machine (see [`crate::inet`]).
    Net(crate::inet::Ref),
    /// A kernel transaction file (selinuxfs `create`): each write computes
    /// the answer the next read returns.
    Txn(Rc<RefCell<Vec<u8>>>, fn(&[u8]) -> Vec<u8>),
    Epoll(Rc<RefCell<Epoll>>),
    /// Shared memory (memfd or `/dev/ashmem`), with its file position.
    Shm(ShmRef, Rc<Cell<u64>>),
    /// An open binder device.
    Binder(Rc<crate::binder::BinderFile>),
    /// A goldfish pipe to the host's graphics (see [`crate::gpu`]).
    Gpu(crate::gpu::ConnRef),
    /// The goldfish address space device (see [`crate::gpu::AddrSpace`]).
    AddrSpace(crate::gpu::AddrSpaceRef),
    /// `/dev/goldfish_sync`, or a fence (sync file) it made. The host runs
    /// GL synchronously, so every fence is already signaled; this is the
    /// guest CLOCK_MONOTONIC time (ns) it signaled at (0 for the device).
    Sync(u64),
    File(HostFile),
    /// A file on a read-only partition, from the system pack (see
    /// [`crate::pack`]), with its file position.
    Image(ShmRef, Rc<Cell<u64>>),
    /// A directory; entries are listed when first read: (inode, d_type, name).
    Dir(Option<Vec<(u64, u8, String)>>, usize),
}

pub struct Fd {
    pub node: Node,
    /// Normalized guest path ("" for stdio).
    pub path: String,
    pub flags: u64,
    pub cloexec: bool,
    /// Opened through shared storage: the mount point, which the guest is
    /// told `path` (under [`MEDIA`]) is under.
    via: Option<&'static str>,
}

/// Where shared storage is kept.
const MEDIA: &str = "/data/media";

impl Fd {
    /// The path as the guest knows it (`/proc/self/fd/<n>`).
    pub fn shown(&self) -> String {
        match (self.via, self.path.strip_prefix(MEDIA)) {
            (Some(at), Some(rest)) => format!("{at}{rest}"),
            _ => self.path.clone(),
        }
    }
}

/// What the guest set on a file that the host can't keep.
#[derive(Default, Clone, PartialEq)]
struct Meta {
    owner: (u32, u32),
    perm: Option<u32>,
    /// Kept after the run (not in a per-run mount such as /dev).
    keep: bool,
}

/// Every [`Meta`], by guest path, and the root's [`META_TABLE`] that keeps
/// them between runs. Each change adds a line (a later line for a path
/// replaces an earlier one; "path - - -" removes it), as writing thousands
/// of lines out takes milliseconds; the whole table is written at the end,
/// or when it has mostly become old lines.
#[derive(Default)]
struct MetaTable {
    map: HashMap<String, Meta>,
    file: Option<PathBuf>,
    dirty: bool,
    /// The table open for adding lines, and how many it has.
    log: Option<File>,
    lines: usize,
}

impl MetaTable {
    /// The root's table (the guest's changes, kept), then those `hf image
    /// extract` wrote in directories under it (each partition or APEX,
    /// paths relative to it; read again every run).
    fn load(root: Option<&Path>, own: Option<&Path>) -> MetaTable {
        let file = own.or(root).map(|r| r.join(META_TABLE));
        let mut map = HashMap::new();
        let mut lines = 0;
        let mut dirs = root.map(table_dirs).unwrap_or_default();
        if let Some(own) = own {
            dirs.retain(|(g, _)| !is_own(g));
            dirs.insert(0, (String::new(), own.to_path_buf()));
        }
        // Subdirectory tables first: the root's (newer changes) wins.
        for (prefix, dir) in dirs.iter().rev() {
            let Ok(text) = fs::read_to_string(dir.join(META_TABLE)) else { continue };
            let keep = prefix.is_empty() && own.is_none_or(|o| o == dir.as_path());
            for l in text.lines() {
                let mut f = l.rsplitn(4, ' ');
                let (Some(perm), Some(gid), Some(uid), Some(path)) = (f.next(), f.next(), f.next(), f.next()) else { continue };
                lines += keep as usize;
                if uid == "-" {
                    map.remove(&normalize("/", &format!("{prefix}{path}")));
                    continue;
                }
                let perm = if perm == "-" { None } else { u32::from_str_radix(perm, 8).ok() };
                let (Ok(uid), Ok(gid)) = (uid.parse(), gid.parse()) else { continue };
                let g = normalize("/", &format!("{prefix}{path}"));
                if own.is_some() && !keep && is_own(&g) {
                    continue; // another phone's
                }
                map.insert(g, Meta { owner: (uid, gid), perm, keep });
            }
        }
        MetaTable { map, file, dirty: false, log: None, lines }
    }

    fn line(p: &str, m: &Meta) -> String {
        format!("{p} {} {} {}\n", m.owner.0, m.owner.1, m.perm.map_or("-".into(), |v| format!("{v:o}")))
    }

    /// `path` was given a new entry, or lost the one it had: keep that.
    fn changed(&mut self, path: &str) {
        let line = self.map.get(path).filter(|m| m.keep).map_or_else(|| format!("{path} - - -\n"), |m| Self::line(path, m));
        let Some(file) = &self.file else { return };
        self.dirty = true;
        if self.lines > 2 * self.map.len() + 4096 {
            return self.save();
        }
        if self.log.is_none() {
            self.log = OpenOptions::new().append(true).create(true).open(file).ok();
            if let Some(f) = &mut self.log {
                // (A killed run may have left half a line.)
                let _ = f.write_all(b"\n");
            }
        }
        if let Some(f) = &mut self.log {
            let _ = f.write_all(line.as_bytes());
            self.lines += 1;
        }
    }

    /// Set `path`'s entry.
    fn set(&mut self, path: String, m: Meta) {
        let old = self.map.insert(path.clone(), m.clone());
        if old.as_ref() != Some(&m) && (m.keep || old.is_some_and(|o| o.keep)) {
            self.changed(&path);
        }
    }

    fn remove(&mut self, path: &str) -> Option<Meta> {
        let old = self.map.remove(path);
        if old.as_ref().is_some_and(|m| m.keep) {
            self.changed(path);
        }
        old
    }

    fn save(&mut self) {
        let Some(file) = &self.file else { return };
        self.log = None;
        let mut lines: Vec<String> = self.map.iter().filter(|(_, m)| m.keep).map(|(p, m)| Self::line(p, m)).collect();
        lines.sort();
        let _ = fs::write(file, lines.concat());
        self.lines = lines.len();
        self.dirty = false;
    }
}

impl Drop for MetaTable {
    fn drop(&mut self) {
        if self.dirty {
            self.save();
        }
    }
}

/// Linux `struct stat` fields we fill in.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct Stat {
    /// Owner (user, group): 0 unless the guest changed it (see `Vfs::meta`).
    pub uid: u32,
    pub gid: u32,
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
        put(24, &self.uid.to_le_bytes());
        put(28, &self.gid.to_le_bytes());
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

#[derive(Clone, Copy, PartialEq)]
enum CacheMode {
    On,
    Off,
    Check,
}

pub struct Vfs {
    pub root: Option<PathBuf>,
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
    /// Bind mounts of directories: mount point -> source directory (guest
    /// paths). A path under a mount point is walked as one under its
    /// source, so both name the same files (`/data/user/0` is `/data/data`).
    binds: Rc<RefCell<HashMap<String, String>>>,
    pub loops: Rc<RefCell<crate::loopdev::Loops>>,
    /// Pseudo-terminals, by number. (A side is a [`Node::Sock`] with the
    /// path `/dev/pts/<n>`, or `/dev/ptmx:<n>` for the master.)
    ptys: Rc<RefCell<Vec<crate::ipc::Pty>>>,
    pub mapper: Rc<RefCell<crate::loopdev::Mapper>>,
    /// Mounted loop devices, in order: device, mount point, file system.
    pub loop_mounts: Rc<RefCell<Vec<(String, String, String)>>>,
    /// Mounted shared storage: mount point, connection (see [`crate::fuse`]).
    pub fuse_mounts: Rc<RefCell<Vec<(String, crate::fuse::Ref)>>>,
    /// Who wants to know of changed files (see [`crate::watch`]).
    watchers: crate::watch::Hub,
    /// Host `stat` results (or errors: most lookups there are the linker
    /// probing for libraries that aren't) for paths on the read-only
    /// partitions, which never change; each Windows lookup costs ~100 µs.
    ro_stats: Rc<RefCell<HashMap<String, Result<Stat, i64>>>>,
    /// Directories of the read-only partitions that were listed, by guest
    /// path (see [`Vfs::listed`]).
    ro_dirs: Rc<RefCell<HashMap<String, Option<Listing>>>>,
    /// Host `stat` results for paths (symlinks resolved) elsewhere, or
    /// ENOENT for those the host said don't exist. HyperFluid is the only
    /// one changing the files while it runs, and everything that makes,
    /// removes or renames one goes through this type and calls
    /// [`Vfs::changed`]. Contents change only through open handles: a file
    /// that has one that can write (see [`HostFile`]), or a second name
    /// (which `changed` wouldn't know of), is not kept here.
    stats: Rc<RefCell<HashMap<String, Result<Stat, i64>>>>,
    writers: Writers,
    /// What [`Vfs::walk`] answered, without and with the last component
    /// followed. Only links and bind mounts matter to it: any change to
    /// those clears it.
    walks: Rc<RefCell<[HashMap<String, String>; 2]>>,
    /// `HF_VFS_CACHE=0`: ask the host every time. `HF_VFS_CACHE=check`: ask
    /// it too, report each cached answer that is wrong ("[vfs] STALE"),
    /// and use the host's.
    mode: CacheMode,
    /// Wrong answers found by `check`.
    stale: Rc<Cell<u64>>,
    /// The contents of the read-only partitions' files.
    pack: Rc<RefCell<Option<crate::pack::Pack>>>,
    /// HyperFluid's own files on the read-only partitions, by real guest
    /// path: they replace the image's, or are there besides them. They come
    /// before `ro_stats` and the pack, which so only ever know the image's.
    overlay: &'static [crate::desktop::Own],
    /// Binder devices (shared by the whole guest).
    pub binder: crate::binder::Hub,
    /// Android's property service (with a guest root; shared by the whole guest).
    pub props: Option<crate::props::ServiceRef>,
    /// Android's log daemon socket (with a guest root; shared).
    pub logd: Option<crate::logd::LogdRef>,
    /// Where this phone's own files are, if not in the root (`HF_DATA`): so
    /// several can run from one image. See [`OWN_DIRS`].
    own: Option<PathBuf>,
    /// Guest directories backed by a fresh host directory for this run
    /// (`/dev`, as the tmpfs it is on a device): (guest path, directory).
    mounts: Rc<Vec<(String, Rc<TempDir>)>>,
    /// Paths of Unix sockets bound to a file name (the host file is empty;
    /// `stat` reports a socket).
    /// The page cache: the memory behind `MAP_SHARED` mappings of regular
    /// files, one object per host file while any mapping of it is alive,
    /// so that every process mapping the file sees the same pages. (The
    /// pages are not written back to the host file.)
    /// Guest path -> the target of the host symlink there, or None for
    /// anything else (or nothing): what [`Vfs::walk`] learns, since on
    /// Windows each check opens the file. [`Vfs::changed`] forgets them.
    link_cache: Rc<RefCell<HashMap<String, Option<String>>>>,
    /// Extended attributes set by the guest: guest path -> name -> value.
    /// Kept for the run (host files can't hold them).
    pub xattrs: Rc<RefCell<HashMap<String, std::collections::BTreeMap<String, Vec<u8>>>>>,
    /// Owners and permissions set by the guest (`chown`, `chmod`), by
    /// guest path: the host keeps neither. installd checks them.
    meta: Rc<RefCell<MetaTable>>,
    /// Host file -> its cached pages, with the size and modification time
    /// they were read at (a file changed since gets fresh pages).
    page_cache: Rc<RefCell<HashMap<PathBuf, CachedFile>>>,
    /// BPF objects pinned in the BPF filesystem, by guest path (each also
    /// has an empty host file there, for listings, stat and chmod).
    bpf_pins: Rc<RefCell<HashMap<String, crate::bpf::Obj>>>,
    kernel: Rc<std::cell::OnceCell<crate::kconfig::Kernel>>,
    /// Which cgroup each process is in (see [`crate::cgroup`]).
    pub cgroups: Rc<RefCell<crate::cgroup::Members>>,
    /// Netfilter's tables (see [`crate::netfilter`]).
    pub netfilter: Rc<RefCell<crate::netfilter::Tables>>,
    /// Routes and rules (see [`crate::netlink`]).
    net: Rc<RefCell<crate::netlink::Net>>,
    /// The host renderer's state (see [`crate::gpu`]).
    pub gpu: crate::gpu::HostRef,
    /// (A bound datagram socket's entry is kept here: it stays reachable
    /// until the name is unlinked.)
    socket_files: Rc<RefCell<HashMap<String, Option<ListenerRef>>>>,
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

/// `/proc/pressure/*`: nothing ever waits for the CPU, memory or storage.
/// (The guest's memory is the host's, which doesn't run out here.)
const PRESSURE: &str = "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";

/// Android's shared memory device. (Newer versions only use the name that
/// ends in the boot id, which old apps don't know.)
fn is_ashmem(path: &str) -> bool {
    path.strip_prefix("/dev/ashmem").is_some_and(|id| id.is_empty() || SYSCTL_DEFAULTS.contains(&("kernel/random/boot_id", id)))
}

/// The goldfish pipe device (by its current and older names).
fn is_gpu_pipe(path: &str) -> bool {
    matches!(path, "/dev/goldfish_pipe_dprctd" | "/dev/goldfish_pipe" | "/dev/qemu_pipe")
}

/// The number of `/dev/pts/<n>`.
fn pts(path: &str) -> Option<usize> {
    path.strip_prefix("/dev/pts/")?.parse().ok()
}

/// The pseudo-terminal a descriptor with this path is a side of.
pub fn pty_of(path: &str) -> Option<usize> {
    pts(path).or_else(|| path.strip_prefix("/dev/ptmx:")?.parse().ok())
}

fn device(path: &str) -> Option<Dev> {
    match path {
        // (hvc1: where the emulator image sends its log.)
        "/dev/null" | "/dev/hvc1" => Some(Dev::Null),
        "/dev/zero" => Some(Dev::Zero),
        "/dev/kmsg" => Some(Dev::Kmsg),
        // ftrace markers (atrace): accepted and dropped.
        "/sys/kernel/tracing/trace_marker" | "/sys/kernel/debug/tracing/trace_marker" => Some(Dev::Null),
        "/dev/urandom" | "/dev/random" | "/dev/hw_random" => Some(Dev::Random),
        "/dev/dma_heap/system" => Some(Dev::Heap),
        _ => None,
    }
}

/// The path of a buffer from the DMA heap.
const DMA_BUF: &str = "/dmabuf:";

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
/// Owners and permissions the guest set (see `Vfs::meta`), at the root:
/// "path uid gid perm" per line, perm in octal or "-".
pub const META_TABLE: &str = ".hfmeta";
/// Entries in each path cache before it starts over.
const CACHE_MAX: usize = 1 << 17;


/// A listed directory: its names in lower case, each with the name as it is
/// and what is there.
type Listing = HashMap<String, (String, Listed)>;

/// What a directory's listing tells of a name in it.
#[derive(Clone, Debug, PartialEq)]
enum Listed {
    Absent,
    /// A regular file, and its `stat`.
    File(Stat),
    /// A directory. (Its times in the listing may be old ones.)
    Dir,
    /// Ask the host.
    Unsure,
}

/// A file's cached pages, and the size and modification time they match.
type CachedFile = (std::rc::Weak<RefCell<crate::memory::Shm>>, u64, std::time::SystemTime);

/// Characters a Windows file name can't hold. In host names they become
/// private-use characters U+F000 + the character (as WSL and Cygwin do),
/// so guest names like `u:object_r:default_prop:s0` can still be stored.
const HOST_RESERVED: &[char] = &[':', '*', '?', '"', '<', '>', '|', '\\'];

/// A guest file name as the host stores it.
fn host_name(c: &str) -> std::borrow::Cow<'_, str> {
    if !cfg!(windows) || !c.contains(HOST_RESERVED) {
        return c.into();
    }
    c.chars().map(|ch| if HOST_RESERVED.contains(&ch) { char::from_u32(0xf000 + ch as u32).unwrap() } else { ch }).collect::<String>().into()
}

/// A host file name as the guest sees it (undoing [`host_name`]).
fn guest_name(h: &str) -> String {
    h.chars()
        .map(|ch| match ch as u32 {
            v @ 0xf000..=0xf07f if HOST_RESERVED.contains(&char::from_u32(v - 0xf000).unwrap()) => char::from_u32(v - 0xf000).unwrap(),
            _ => ch,
        })
        .collect()
}

/// Kernel tunables (`/proc/sys`) with Linux's defaults. They are plain
/// files for the run: what the guest writes, it reads back; tunables not
/// listed are created when first written (as init.rc does).
/// `/sys/devices/system/cpu` of a machine with one processor. Android's
/// CpuMonitorService reports an error without it, early in system_server's
/// start: the report needs the dropbox service, whose absence is an error to
/// report too, and so on thousands of times until dropbox starts.
const SYS_CPU: &[(&str, &str)] = &[
    ("possible", "0"),
    ("present", "0"),
    ("online", "0"),
    ("offline", ""),
    ("kernel_max", "0"),
    ("cpufreq/policy0/affected_cpus", "0"),
    ("cpufreq/policy0/related_cpus", "0"),
    ("cpufreq/policy0/cpuinfo_min_freq", "2000000"),
    ("cpufreq/policy0/cpuinfo_max_freq", "2000000"),
    ("cpufreq/policy0/cpuinfo_cur_freq", "2000000"),
    ("cpufreq/policy0/scaling_min_freq", "2000000"),
    ("cpufreq/policy0/scaling_max_freq", "2000000"),
    ("cpufreq/policy0/scaling_cur_freq", "2000000"),
    ("cpufreq/policy0/scaling_available_frequencies", "2000000"),
    ("cpufreq/policy0/scaling_governor", "performance"),
];

/// A minimal tracefs, mounted at `/sys/kernel/tracing` and
/// `/sys/kernel/debug/tracing`: the atrace HAL aborts unless the event root
/// stats, and init, atrace and perfetto write these control files. Writes
/// are kept (as plain files) but nothing is ever traced; `trace_marker` is
/// a null device (see [`device`]), and tracing stays off.
const TRACEFS: &[(&str, &str)] = &[
    ("tracing_on", "0"),
    ("buffer_size_kb", "1408"),
    ("buffer_total_size_kb", "1408"),
    ("trace_clock", "[local] global counter uptime perf mono mono_raw boot"),
    ("current_tracer", "nop"),
    ("available_tracers", "nop"),
    ("set_event", ""),
    ("set_ftrace_filter", ""),
    ("saved_cmdlines_size", "128"),
    ("saved_cmdlines", ""),
    ("synthetic_events", ""),
    ("trace", ""),
    ("trace_options", ""),
    ("options/overwrite", "1"),
    ("options/print-tgid", "0"),
    ("options/record-tgid", "0"),
    ("per_cpu/cpu0/trace", ""),
    ("per_cpu/cpu0/trace_pipe_raw", ""),
    ("per_cpu/cpu0/stats", ""),
    ("events/enable", "0"),
    ("events/header_page", ""),
    ("events/header_event", ""),
    ("events/sched/sched_switch/enable", "0"),
    ("events/sched/sched_wakeup/enable", "0"),
    ("events/sched/sched_waking/enable", "0"),
    ("events/sched/sched_wakeup_new/enable", "0"),
    ("events/sched/sched_blocked_reason/enable", "0"),
    ("events/sched/sched_cpu_hotplug/enable", "0"),
    ("events/sched/sched_pi_setprio/enable", "0"),
    ("events/sched/sched_process_exit/enable", "0"),
    ("events/sched/sched_process_free/enable", "0"),
    ("events/power/cpu_frequency/enable", "0"),
    ("events/power/cpu_idle/enable", "0"),
    ("events/power/clock_enable/enable", "0"),
    ("events/power/clock_disable/enable", "0"),
    ("events/power/clock_set_rate/enable", "0"),
    ("events/power/suspend_resume/enable", "0"),
    ("events/power/gpu_frequency/enable", "0"),
    ("events/binder/binder_transaction/enable", "0"),
    ("events/binder/binder_transaction_received/enable", "0"),
    ("events/binder/binder_transaction_alloc_buf/enable", "0"),
    ("events/binder/binder_set_priority/enable", "0"),
    ("events/binder/binder_lock/enable", "0"),
    ("events/binder/binder_locked/enable", "0"),
    ("events/binder/binder_unlock/enable", "0"),
    ("events/cgroup/enable", "0"),
    ("events/irq/enable", "0"),
    ("events/ipi/enable", "0"),
    ("events/workqueue/enable", "0"),
    ("events/regulator/enable", "0"),
    ("events/kmem/rss_stat/enable", "0"),
    ("events/kmem/ion_heap_grow/enable", "0"),
    ("events/kmem/ion_heap_shrink/enable", "0"),
    ("events/task/task_newtask/enable", "0"),
    ("events/task/task_rename/enable", "0"),
    ("events/oom/oom_score_adj_update/enable", "0"),
    ("events/oom/mark_victim/enable", "0"),
    ("events/vmscan/mm_vmscan_direct_reclaim_begin/enable", "0"),
    ("events/vmscan/mm_vmscan_direct_reclaim_end/enable", "0"),
    ("events/vmscan/mm_vmscan_kswapd_wake/enable", "0"),
    ("events/vmscan/mm_vmscan_kswapd_sleep/enable", "0"),
    ("events/block/block_rq_issue/enable", "0"),
    ("events/block/block_rq_complete/enable", "0"),
    ("events/ext4/ext4_sync_file_enter/enable", "0"),
    ("events/ext4/ext4_sync_file_exit/enable", "0"),
    ("events/filemap/enable", "0"),
    ("events/dma_fence/enable", "0"),
    ("events/gpu_mem/gpu_mem_total/enable", "0"),
    ("events/thermal/thermal_temperature/enable", "0"),
    ("events/thermal/cdev_update/enable", "0"),
    ("events/raw_syscalls/sys_enter/filter", "none"),
    ("events/raw_syscalls/sys_exit/filter", "none"),
];

/// The paths of TCP sockets' descriptors.
const TCP4: &str = "socket:tcp4";
const TCP6: &str = "socket:tcp6";

const SYSCTL_DEFAULTS: &[(&str, &str)] = &[
    ("kernel/kptr_restrict", "0"),
    ("kernel/dmesg_restrict", "0"),
    ("kernel/randomize_va_space", "2"),
    ("kernel/perf_event_paranoid", "2"),
    ("kernel/panic_on_oops", "1"),
    ("kernel/hostname", "localhost"),
    ("kernel/osrelease", crate::kconfig::RELEASE),
    ("kernel/pid_max", "32768"),
    ("kernel/random/boot_id", "6b5c1a3e-0000-4000-8000-687970657266"),
    ("kernel/random/entropy_avail", "256"),
    ("kernel/core_pattern", "core"),
    ("kernel/sched_child_runs_first", "0"),
    ("kernel/unprivileged_bpf_disabled", "0"),
    ("net/core/bpf_jit_enable", "1"),
    ("net/core/bpf_jit_harden", "0"),
    ("net/core/bpf_jit_kallsyms", "0"),
    ("net/core/bpf_jit_limit", "264241152"),
    ("vm/mmap_min_addr", "32768"),
    ("vm/overcommit_memory", "0"),
    ("vm/max_map_count", "65530"),
    ("vm/mmap_rnd_bits", "18"),
    ("fs/protected_symlinks", "1"),
    ("fs/protected_hardlinks", "1"),
    ("fs/suid_dumpable", "0"),
    ("net/core/somaxconn", "4096"),
    ("net/ipv4/ip_forward", "0"),
    ("net/ipv4/tcp_rmem", "4096\t131072\t6291456"),
    ("net/ipv4/tcp_wmem", "4096\t16384\t4194304"),
];

/// Those of each network interface: directory, name and value.
const INTERFACE_DEFAULTS: &[(&str, &str, &str)] = &[
    ("ipv4/conf", "forwarding", "0"),
    ("ipv4/neigh", "base_reachable_time_ms", "30000"),
    ("ipv4/neigh", "ucast_solicit", "3"),
    ("ipv4/neigh", "mcast_solicit", "3"),
    ("ipv4/neigh", "mcast_resolicit", "0"),
    ("ipv4/neigh", "retrans_time_ms", "1000"),
    ("ipv6/conf", "forwarding", "0"),
    ("ipv6/conf", "disable_ipv6", "0"),
    ("ipv6/conf", "accept_ra", "1"),
    ("ipv6/conf", "accept_ra_defrtr", "1"),
    ("ipv6/conf", "accept_ra_info_min_plen", "0"),
    ("ipv6/conf", "accept_ra_min_lft", "0"),
    ("ipv6/conf", "accept_ra_rt_info_min_plen", "0"),
    ("ipv6/conf", "accept_ra_rt_info_max_plen", "0"),
    ("ipv6/conf", "accept_ra_rt_table", "0"),
    ("ipv6/conf", "accept_dad", "1"),
    ("ipv6/conf", "addr_gen_mode", "0"),
    ("ipv6/conf", "autoconf", "1"),
    ("ipv6/conf", "dad_transmits", "1"),
    ("ipv6/conf", "mtu", "1500"),
    ("ipv6/conf", "ndisc_tclass", "0"),
    ("ipv6/conf", "optimistic_dad", "0"),
    ("ipv6/conf", "proxy_ndp", "0"),
    ("ipv6/conf", "router_solicitation_delay", "1"),
    ("ipv6/conf", "stable_secret", ""),
    ("ipv6/conf", "use_optimistic", "0"),
    ("ipv6/conf", "use_tempaddr", "0"),
    ("ipv6/neigh", "base_reachable_time_ms", "30000"),
    ("ipv6/neigh", "ucast_solicit", "3"),
    ("ipv6/neigh", "mcast_solicit", "3"),
    ("ipv6/neigh", "mcast_resolicit", "0"),
    ("ipv6/neigh", "retrans_time_ms", "1000"),
];

type ListenerRef = Rc<RefCell<crate::ipc::Listener>>;

/// A directory that exists for one run (a `tmpfs` mount), removed after.
pub struct TempDir(pub PathBuf);

impl TempDir {
    fn new(tag: &str) -> std::io::Result<TempDir> {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!("hf-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p)?;
        Ok(TempDir(p))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Guest directories a phone writes to: each phone's own, even when it
/// shares the root with others.
const OWN_DIRS: [&str; 9] = ["cache", "config", "data", "data_mirror", "metadata", "mnt", "postinstall", "storage", "tmp"];

/// Is this guest path in one of [`OWN_DIRS`]?
fn is_own(path: &str) -> bool {
    path.strip_prefix('/').and_then(|p| p.split('/').next()).is_some_and(|d| OWN_DIRS.contains(&d))
}

/// Where tables written by `hf image extract` may be: the root and each
/// directory up to two levels under it, as (guest prefix, host dir).
fn table_dirs(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = vec![(String::new(), root.to_path_buf())];
    let mut dirs = vec![(String::new(), root.to_path_buf(), 0)];
    while let Some((g, dir, depth)) = dirs.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                let g = format!("{g}/{}", e.file_name().to_string_lossy());
                out.push((g.clone(), e.path()));
                if depth < 1 {
                    dirs.push((g, e.path(), depth + 1));
                }
            }
        }
    }
    out
}

fn load_links(root: Option<&Path>, own: Option<&Path>) -> std::collections::BTreeMap<String, String> {
    let mut m = std::collections::BTreeMap::new();
    let Some(root) = root else { return m };
    let mut tables: Vec<_> = table_dirs(root).into_iter().map(|(g, d)| (g, d.join(SYMLINK_TABLE))).collect();
    if let Some(own) = own {
        // This phone's table has all of the root's too, from its first run on.
        let table = own.join(SYMLINK_TABLE);
        let first = !table.exists();
        tables.retain(|(g, _)| !is_own(g) && (first || !g.is_empty()));
        tables.push((String::new(), table));
    }
    for (prefix, file) in tables {
        let Ok(text) = fs::read_to_string(&file) else { continue };
        for line in text.lines() {
            if let Some((p, t)) = line.split_once(" -> ") {
                // (Not what another phone left in the root itself.)
                if own.is_some_and(|o| !file.starts_with(o) && is_own(&format!("{prefix}{p}"))) {
                    continue;
                }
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
        let own = root.as_ref().and_then(|_| std::env::var_os("HF_DATA")).filter(|d| !d.is_empty()).map(PathBuf::from);
        Self::with_own(root, own, clock)
    }

    /// As [`Vfs::with_clock`], with this phone's own files in `own`.
    pub fn with_own(root: Option<PathBuf>, own: Option<PathBuf>, clock: Clock) -> Self {
        let root_dir = root.clone();
        if let Some(root) = &root_dir {
            if let Some(own) = &own {
                for d in OWN_DIRS {
                    let _ = fs::create_dir_all(own.join(d));
                }
            }
            crate::inet::prepare(root, own.as_ref().unwrap_or(root));
        }
        let stdio = |node, path: &str| Some(Fd { node, path: path.into(), flags: 0, cloexec: false, via: None });
        let sockets: Registry = Rc::new(RefCell::new(HashMap::new()));
        let props = root.as_deref().map(|r| crate::props::Service::from_root(r, &sockets));
        let logd = root.as_ref().map(|_| crate::logd::Logd::start(&sockets));
        let mounts = root.as_ref().and_then(|_| TempDir::new("dev").ok()).map(|d| {
            // What init's first stage creates in /dev.
            for sub in ["socket", "pts", "block", "input"] {
                let _ = fs::create_dir(d.0.join(sub));
            }
            for f in crate::input::files() {
                let _ = fs::write(d.0.join("input").join(f), ""); // (for listings)
            }
            let mut m = vec![("/dev".to_string(), Rc::new(d))];
            if let Ok(sys) = TempDir::new("sysctl") {
                for (path, value) in SYSCTL_DEFAULTS {
                    let p = sys.0.join(path);
                    let _ = fs::create_dir_all(p.parent().unwrap());
                    let _ = fs::write(p, format!("{value}\n"));
                }
                for (dir, name, value) in INTERFACE_DEFAULTS {
                    let all: &[&str] = if dir.ends_with("conf") { &["all", "default", "lo", "dummy0", "eth1"] } else { &["default", "lo", "dummy0", "eth1"] };
                    for i in all {
                        let p = sys.0.join("net").join(dir).join(i);
                        let _ = fs::create_dir_all(&p);
                        let _ = fs::write(p.join(name), format!("{value}\n"));
                    }
                }
                m.push(("/proc/sys".to_string(), Rc::new(sys)));
            }
            // Pressure stall information. (Opening one doesn't open these
            // files: see `PRESSURE`.)
            if let Ok(psi) = TempDir::new("pressure") {
                for f in ["cpu", "io", "memory"] {
                    let _ = fs::write(psi.0.join(f), PRESSURE);
                }
                m.push(("/proc/pressure".to_string(), Rc::new(psi)));
            }
            if let Ok(cpu) = TempDir::new("cpu") {
                for (path, value) in SYS_CPU {
                    let p = cpu.0.join(path);
                    let _ = fs::create_dir_all(p.parent().unwrap());
                    let _ = fs::write(p, format!("{value}\n"));
                }
                m.push(("/sys/devices/system/cpu".to_string(), Rc::new(cpu)));
            }
            if let Ok(t) = TempDir::new("tracefs") {
                for (path, value) in TRACEFS {
                    let p = t.0.join(path);
                    let _ = fs::create_dir_all(p.parent().unwrap());
                    let _ = fs::write(p, if value.is_empty() { String::new() } else { format!("{value}\n") });
                }
                let _ = fs::create_dir(t.0.join("instances"));
                let t = Rc::new(t);
                // (/sys/kernel/debug/tracing is bound to it below, so that
                // each of its files has one name.)
                m.push(("/sys/kernel/tracing".to_string(), t));
            }
            if let Ok(b) = TempDir::new("block") {
                m.push(("/sys/block".to_string(), Rc::new(b)));
            }
            // The network interfaces (but for tunnels).
            if let Ok(net) = TempDir::new("net") {
                for (name, [index, flags, mtu, kind, state]) in [("lo", ["1", "0x9", "65536", "772", "unknown"]), ("dummy0", ["2", "0x82", "1500", "1", "down"]), ("eth1", ["3", "0x1003", "1500", "1", "up"])] {
                    let dir = net.0.join(name);
                    let _ = fs::create_dir(&dir);
                    for (f, v) in [("ifindex", index), ("flags", flags), ("mtu", mtu), ("type", kind), ("address", if name == "eth1" { crate::netlink::MAC_TEXT } else { "00:00:00:00:00:00" }), ("operstate", state)] {
                        let _ = fs::write(dir.join(f), format!("{v}\n"));
                    }
                }
                m.push(("/sys/class/net".to_string(), Rc::new(net)));
            }
            // The power: from the wall, and a battery that is always full.
            // (Without one Android shows an empty battery with a "?".)
            if let Ok(power) = TempDir::new("power") {
                let battery: &[(&str, &str)] = &[
                    ("type", "Battery"),
                    ("present", "1"),
                    ("status", "Full"),
                    ("health", "Good"),
                    ("technology", "Li-ion"),
                    ("capacity", "100"),
                    ("charge_counter", "5000000"), // uAh
                    ("charge_full", "5000000"),
                    ("current_now", "0"),
                    ("voltage_now", "4350000"), // uV
                    ("temp", "250"),            // tenths of a degree
                    ("cycle_count", "1"),
                ];
                for (name, files) in [("ac", &[("type", "Mains"), ("online", "1")][..]), ("battery", battery)] {
                    let dir = power.0.join(name);
                    let _ = fs::create_dir(&dir);
                    for (f, v) in files {
                        let _ = fs::write(dir.join(f), format!("{v}\n"));
                    }
                }
                m.push(("/sys/class/power_supply".to_string(), Rc::new(power)));
            }
            // The unified cgroup hierarchy (the others live in /dev).
            if let Ok(cg) = TempDir::new("cgroup") {
                m.push(("/sys/fs/cgroup".to_string(), Rc::new(cg)));
            }
            // The BPF filesystem, where programs and maps are pinned.
            if let Ok(bpf) = TempDir::new("bpf") {
                m.push(("/sys/fs/bpf".to_string(), Rc::new(bpf)));
            }
            // The in-kernel low memory killer's tunables: with them lmkd
            // just hands its levels to the "kernel" instead of needing
            // PSI pressure events.
            if let Ok(lmk) = TempDir::new("lmk") {
                let p = lmk.0.join("parameters");
                let _ = fs::create_dir(&p);
                let _ = fs::write(p.join("minfree"), "18432,23040,27648,32256,55296,80640\n");
                let _ = fs::write(p.join("adj"), "0,100,200,250,900,950\n");
                m.push(("/sys/module/lowmemorykiller".to_string(), Rc::new(lmk)));
            }
            m
        });
        let mounts = mounts.unwrap_or_default();
        let binds = HashMap::from([("/sys/kernel/debug/tracing", "/sys/kernel/tracing"), ("/sys/class/block", "/sys/block")].map(|(a, b)| (a.to_string(), b.to_string())));
        Self {
            root,
            own: own.clone(),
            cwd: "/".into(),
            fds: vec![stdio(Node::Stdin, ""), stdio(Node::Stdout, ""), stdio(Node::Stderr, "")],
            rng: 0x2545_f491_4f6c_dd1d,
            clock,
            sockets,
            binder: Default::default(),
            props,
            logd,
            mounts: Rc::new(mounts),
            socket_files: Default::default(),
            page_cache: Default::default(),
            link_cache: Default::default(),
            binds: Rc::new(RefCell::new(binds)),
            loops: Default::default(),
            ptys: Default::default(),
            mapper: Default::default(),
            loop_mounts: Default::default(),
            fuse_mounts: Default::default(),
            watchers: Default::default(),
            ro_stats: Default::default(),
            ro_dirs: Default::default(),
            stats: Default::default(),
            writers: Default::default(),
            walks: Default::default(),
            mode: match std::env::var("HF_VFS_CACHE").as_deref() {
                Ok("0") => CacheMode::Off,
                Ok("check") => CacheMode::Check,
                _ => CacheMode::On,
            },
            stale: Default::default(),
            overlay: if root_dir.is_some() { crate::desktop::files(crate::device::current().desktop) } else { &[] },
            pack: Rc::new(RefCell::new(root_dir.as_deref().and_then(crate::pack::Pack::load))),
            xattrs: Default::default(),
            meta: Rc::new(RefCell::new(MetaTable::load(root_dir.as_deref(), own.as_deref()))),
            bpf_pins: Default::default(),
            kernel: Default::default(),
            cgroups: Default::default(),
            netfilter: Default::default(),
            net: Default::default(),
            gpu: Default::default(),
            links: Rc::new(RefCell::new({
                // (a table from an older run may hold links under /dev)
                let mut l = load_links(root_dir.as_deref(), own.as_deref());
                l.retain(|p, _| !(p.starts_with("/dev/") || p.starts_with("/proc/sys/")));
                l
            })),
        }
    }

    /// The kernel HyperFluid is to this image.
    pub fn kernel(&self) -> &crate::kconfig::Kernel {
        self.kernel.get_or_init(|| {
            let k = crate::kconfig::Kernel::of_image(|p| Some(String::from_utf8_lossy(&self.read_file(p).ok()?).into_owned()));
            if let Some((_, sys)) = self.mounts.iter().find(|(at, _)| at == "/proc/sys").filter(|_| k.release != crate::kconfig::RELEASE) {
                let _ = fs::write(sys.0.join("kernel/osrelease"), format!("{}\n", k.release));
            }
            k
        })
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Where this phone's own files are.
    pub fn own_root(&self) -> Option<&Path> {
        self.own.as_deref().or(self.root())
    }

    /// Is `g` inside one of the per-run mounts?
    fn in_mount(&self, g: &str) -> bool {
        self.mounts.iter().any(|(m, _)| under(g, m))
    }

    /// Host path for a guest path with no symlinks left in it (see [`Vfs::walk`]).
    ///
    /// Each guest component must be one plain file name to the host too.
    /// Otherwise pushing it could leave the root: on Windows `C:` or `\\x`
    /// replaces the whole path, `a\..\..` climbs, and `a:b` names a data
    /// stream. Those characters are escaped first (see [`host_name`]); any
    /// name still not plain doesn't exist in the guest (ENOENT).
    fn map(&self, real: &str) -> Result<PathBuf, i64> {
        use std::path::Component;
        let (mut p, rest) = match self.mounts.iter().find(|(m, _)| under(real, m)) {
            Some((m, dir)) => (dir.0.clone(), &real[m.len()..]),
            None => {
                let own = self.own.as_ref().filter(|_| is_own(real));
                (own.or(self.root.as_ref()).cloned().ok_or(ENOENT)?, real)
            }
        };
        for c in rest.split('/').filter(|c| !c.is_empty()) {
            let c = host_name(c);
            let mut comps = Path::new(c.as_ref()).components();
            let plain = matches!(comps.next(), Some(Component::Normal(n)) if n == c.as_ref()) && comps.next().is_none();
            if !plain {
                return Err(ENOENT);
            }
            p.push(c.as_ref());
        }
        Ok(p)
    }

    /// Resolve symlinks in a guest path *inside the guest*: the host never
    /// follows a link, so a link (absolute or full of `..`) cannot point
    /// outside the root. An absolute target is relative to the guest `/`.
    /// With `follow_last` false, a symlink as the last component is kept
    /// (for lstat, readlink, unlink, rename).
    pub fn walk(&self, gpath: &str, follow_last: bool) -> Result<String, i64> {
        let known = self.walks.borrow()[follow_last as usize].get(gpath).cloned();
        match known {
            Some(w) if self.mode == CacheMode::On => return Ok(w),
            Some(w) => {
                let now = self.walk_links(gpath, follow_last);
                if now.as_ref() != Ok(&w) {
                    self.report_stale("walk", gpath, &Ok::<_, i64>(w), &now);
                }
                return now;
            }
            None => {}
        }
        let w = self.walk_links(gpath, follow_last)?;
        if self.mode != CacheMode::Off {
            let mut walks = self.walks.borrow_mut();
            let map = &mut walks[follow_last as usize];
            if map.len() >= CACHE_MAX {
                map.clear();
            }
            map.insert(gpath.to_string(), w.clone());
        }
        Ok(w)
    }

    fn report_stale(&self, what: &str, path: &str, cached: &dyn std::fmt::Debug, host: &dyn std::fmt::Debug) {
        self.stale.set(self.stale.get() + 1);
        eprintln!("[vfs] STALE {what} {path}: cached {cached:?}, host {host:?}");
    }

    /// The target of the host symlink at guest path `real`, if it is one.
    fn host_link(&self, real: &str) -> Result<Option<String>, i64> {
        let known = self.link_cache.borrow().get(real).cloned();
        if let (Some(l), CacheMode::On) = (&known, self.mode) {
            return Ok(l.clone());
        }
        let listed = self.listed(real);
        if self.mode == CacheMode::On && listed != Listed::Unsure {
            return Ok(None);
        }
        let _op = crate::hv::stats::file_op("link", real);
        let host = self.map(real)?;
        let l = match fs::symlink_metadata(&host) {
            Ok(md) if is_link(&md) => Some(fs::read_link(&host).map_err(|e| io_errno(&e))?.to_string_lossy().replace('\\', "/")),
            _ => None,
        };
        if l.is_some() && listed != Listed::Unsure {
            self.report_stale("listing", real, &listed, &l);
        }
        match known {
            Some(k) if k != l => self.report_stale("link", real, &k, &l),
            Some(_) => {}
            None if self.mode == CacheMode::Off => {}
            None => {
                let mut links = self.link_cache.borrow_mut();
                if links.len() >= CACHE_MAX {
                    links.clear();
                    // (`changed` looks here for links to tell whether to.)
                    self.forget_walks();
                }
                links.insert(real.to_string(), l.clone());
            }
        }
        Ok(l)
    }

    /// What is at guest path `real` on a read-only partition, from one
    /// listing of its directory: boots ask for thousands of names there, and
    /// on Windows asking for each opens a file.
    fn listed(&self, real: &str) -> Listed {
        if self.mode == CacheMode::Off || !read_only_fs(real) {
            return Listed::Unsure;
        }
        let Some((dir, name)) = real.rsplit_once('/').filter(|(d, _)| read_only_fs(d)) else { return Listed::Unsure };
        let mut dirs = self.ro_dirs.borrow_mut();
        if !dirs.contains_key(dir) {
            let l = self.map(dir).ok().and_then(|h| Self::list(dir, &h));
            dirs.insert(dir.to_string(), l);
        }
        let Some(l) = &dirs[dir] else { return Listed::Unsure };
        match l.get(&name.to_lowercase()) {
            None => Listed::Absent,
            Some((n, what)) if n == name => what.clone(),
            // (Windows finds it whatever the case.)
            Some(_) => Listed::Unsure,
        }
    }

    fn list(dir: &str, host: &Path) -> Option<Listing> {
        let _op = crate::hv::stats::file_op("listing", dir);
        let mut l = Listing::new();
        for e in fs::read_dir(host).ok()? {
            let e = e.ok()?;
            let name = guest_name(&e.file_name().to_string_lossy());
            let what = match e.metadata() {
                Ok(m) if is_link(&m) => Listed::Unsure,
                Ok(m) if m.is_dir() => Listed::Dir,
                Ok(m) if m.is_file() => Listed::File(Self::stat_of(&format!("{dir}/{name}"), &m)),
                _ => Listed::Unsure,
            };
            // (Names that differ only in case: the host decides.)
            let what = if l.contains_key(&name.to_lowercase()) { Listed::Unsure } else { what };
            l.insert(name.to_lowercase(), (name, what));
        }
        Some(l)
    }

    fn forget_walks(&self) {
        for m in self.walks.borrow_mut().iter_mut() {
            m.clear();
        }
    }

    fn walk_links(&self, gpath: &str, follow_last: bool) -> Result<String, i64> {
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
            if let Some(src) = self.binds.borrow().get(&g) {
                // A bind mount: continue from its source (not a symlink:
                // it holds even for the last component).
                done = src.split('/').filter(|c| !c.is_empty()).map(String::from).collect();
                continue;
            }
            let target = match self.links.borrow().get(&g) {
                Some(t) => t.clone(),
                None => match self.host_link(&g)? {
                    Some(t) => t,
                    None => continue,
                },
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

    /// The file at guest path `real` was made, removed or replaced (or is
    /// about to be): forget what was known about the name, and its
    /// directory's `stat`. With `tree`, also about everything under it (a
    /// directory moved, or came with files in it).
    fn changed(&self, real: &str, tree: bool) {
        if read_only_fs(real) {
            // (Only what isn't mounted read-only in earnest: /apex/x/y.)
            let mut dirs = self.ro_dirs.borrow_mut();
            dirs.retain(|d, _| !under(d, real) && real.rsplit_once('/').is_none_or(|(p, _)| p != d));
        }
        let mut links = self.link_cache.borrow_mut();
        let was_link = matches!(links.remove(real), Some(Some(_))) || self.links.borrow().contains_key(real);
        let mut stats = self.stats.borrow_mut();
        stats.remove(real);
        if let Some((dir, _)) = real.rsplit_once('/') {
            stats.remove(dir);
        }
        if tree {
            links.retain(|p, _| !under(p, real));
            stats.retain(|p, _| !under(p, real));
        }
        if tree || was_link {
            self.forget_walks();
        }
    }

    /// What is known of `real`'s host `stat` (see `stats`).
    fn known_stat(&self, real: &str) -> Option<Result<Stat, i64>> {
        let known = self.stats.borrow().get(real).cloned()?;
        if self.mode == CacheMode::Check {
            let now = self.map(real).and_then(|h| Self::stat_host(real, &h));
            if now != known {
                self.report_stale("stat", real, &known, &now);
                self.stats.borrow_mut().remove(real);
                return Some(now);
            }
        }
        Some(known)
    }

    /// Keep the host's answer about `real` (not on a read-only partition).
    fn learn(&self, real: &str, r: Result<Stat, i64>) {
        // The root itself also changes with HyperFluid's own files in it.
        let own = |n: &str| matches!(n, SYMLINK_TABLE | META_TABLE | crate::pack::NAME | crate::shaders::NAME | crate::desktop::MODE_FILE);
        if self.mode == CacheMode::Off || real == "/" || own(&real[1..]) {
            return;
        }
        let mut stats = self.stats.borrow_mut();
        if stats.len() >= CACHE_MAX {
            stats.clear();
        }
        stats.insert(real.to_string(), r);
    }

    /// Ask the host for `real`'s `stat`, and keep it if it can't change
    /// unnoticed.
    fn ask_stat(&self, real: &str) -> Result<Stat, i64> {
        let _op = crate::hv::stats::file_op("stat", real);
        let host = self.map(real)?;
        let mut o = OpenOptions::new();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            o.access_mode(0).custom_flags(0x0200_0000); // FILE_FLAG_BACKUP_SEMANTICS: directories too
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.read(true).custom_flags(0o4000); // O_NONBLOCK
        }
        let f = match o.open(&host) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.learn(real, Err(ENOENT));
                return Err(ENOENT);
            }
            Err(_) => return Self::stat_host(real, &host),
        };
        let st = Self::stat_of(real, &f.metadata().map_err(|e| io_errno(&e))?);
        let w = self.writers.borrow();
        let sure = st.is_dir() || file_id(&f).is_some_and(|(id, names)| names == 1 && !w.contains_key(&Some(id)) && !w.contains_key(&None));
        if sure {
            self.learn(real, Ok(st.clone()));
        }
        Ok(st)
    }

    /// Wrap a file just opened as `real`; `write`: it can be written.
    fn opened(&self, real: &str, file: File, write: bool) -> HostFile {
        let writer = write.then(|| {
            let id = file_id(&file).map(|i| i.0);
            *self.writers.borrow_mut().entry(id).or_insert(0) += 1;
            self.stats.borrow_mut().remove(real);
            let tell = (under(real, MEDIA) && !real.contains(TEMP)).then(|| (self.watchers.clone(), real.to_string()));
            Rc::new(Writer(self.writers.clone(), id, tell))
        });
        HostFile { file, writer, temp: None }
    }

    /// `mount --bind source target` for directories: from now on `target`
    /// names `source`. Binding a directory onto itself, or onto something
    /// inside it, changes nothing.
    pub fn bind_mount(&self, source: &str, target: &str) -> Result<(), i64> {
        let (source, target) = (self.walk(source, true)?, normalize("/", target));
        if source == target || source.starts_with(&format!("{target}/")) || target.starts_with(&format!("{source}/")) {
            return Ok(());
        }
        if !self.stat_path(&source)?.is_dir() {
            return Err(ENOTDIR);
        }
        self.binds.borrow_mut().insert(target, source);
        self.forget_walks();
        Ok(())
    }

    /// Loop device `k` was attached or let go: show it in /sys/block.
    pub fn loop_changed(&mut self, k: usize) {
        let dir = format!("/sys/block/loop{k}");
        let file = self.loops.borrow().get(k).map(|b| b.file.clone());
        for d in [dir.clone(), format!("{dir}/queue"), format!("{dir}/loop")] {
            let _ = self.mkdir(&d);
        }
        let mut put = |name: &str, text: String| {
            if let Ok(fd) = self.open(AT_FDCWD, &format!("{dir}/{name}"), 1 | O_CREAT | O_TRUNC) {
                let _ = self.write(fd, text.as_bytes());
                let _ = self.close(fd);
            }
        };
        put("queue/read_ahead_kb", "128\n".into());
        put("loop/backing_file", file.map_or(String::new(), |f| format!("{f}\n")));
    }

    /// The device mapper's files: its control, and the devices there are.
    fn mapper_dev(&self, real: &str) -> Option<Option<usize>> {
        if crate::loopdev::MAPPER.contains(&real) {
            return Some(None);
        }
        let k = crate::loopdev::mapped(real)?;
        self.mapper.borrow().get(k).map(|_| Some(k))
    }

    /// Mapped device `k` was made, started or removed. What the kernel and
    /// ueventd would show of it: /sys/block, and links in /dev/block/mapper.
    pub fn mapped_changed(&mut self, k: usize) {
        let dir = format!("/sys/block/dm-{k}");
        let dev = self.mapper.borrow().get(k).cloned();
        let Some(d) = dev else {
            let gone: Vec<String> = self.links.borrow().iter().filter(|(l, t)| l.starts_with("/dev/block/mapper/") && **t == format!("/dev/block/dm-{k}")).map(|(l, _)| l.clone()).collect();
            for l in gone {
                let _ = self.unlink(&l, false);
            }
            for f in ["dm/name", "dm/uuid"] {
                let _ = self.unlink(&format!("{dir}/{f}"), false);
            }
            for s in 0..256 {
                if self.unlink(&format!("{dir}/slaves/loop{s}"), true).is_err() && s > 0 && !self.stat_path(&format!("{dir}/slaves")).is_ok() {
                    break;
                }
            }
            for f in ["dm", "slaves", "queue", ""] {
                let _ = self.unlink(format!("{dir}/{f}").trim_end_matches('/'), true);
            }
            return;
        };
        for d in ["/dev/block/mapper".to_string(), "/dev/block/mapper/by-uuid".into(), dir.clone(), format!("{dir}/dm"), format!("{dir}/slaves"), format!("{dir}/queue")] {
            let _ = self.mkdir(&d);
        }
        for s in d.slaves() {
            let _ = self.mkdir(&format!("{dir}/slaves/loop{s}"));
        }
        for (f, text) in [("dm/name", &d.name), ("dm/uuid", &d.uuid)] {
            if let Ok(fd) = self.open(AT_FDCWD, &format!("{dir}/{f}"), 1 | O_CREAT | O_TRUNC) {
                let _ = self.write(fd, format!("{text}\n").as_bytes());
                let _ = self.close(fd);
            }
        }
        let _ = self.symlink(&format!("/dev/block/dm-{k}"), &format!("/dev/block/mapper/{}", d.name));
        if !d.uuid.is_empty() {
            let _ = self.symlink(&format!("/dev/block/dm-{k}"), &format!("/dev/block/mapper/by-uuid/{}", d.uuid));
        }
    }

    /// mount(2) of a loop device: an APEX at `/apex/<name>@<version>` is the
    /// module unpacked at `/apex/<name>`.
    pub fn mount_loop(&self, device: &str, target: &str, fs: &str) -> Result<(), i64> {
        let target = normalize("/", target);
        let name = target.rsplit('/').next().unwrap_or("").split('@').next().unwrap_or("");
        let source = format!("/apex/{name}");
        if name.is_empty() || !self.stat_path(&source).is_ok_and(|s| s.is_dir()) {
            eprintln!("[loop] nothing unpacked for {target} (is {source} missing?)");
            return Err(EINVAL);
        }
        self.bind_mount(&source, &target)?;
        self.loop_mounts.borrow_mut().push((device.to_string(), target, fs.to_string()));
        Ok(())
    }

    /// Mount shared storage (`options`: "fd=<n>,..."): from now on `target`
    /// names the directory behind it.
    pub fn mount_fuse(&self, target: &str, options: &str) -> Result<(), i64> {
        let target = normalize("/", target);
        let fd = options.split(',').find_map(|o| o.strip_prefix("fd=")?.parse().ok()).ok_or(EINVAL)?;
        let Node::Fuse(c) = &self.fd(fd)?.node else { return Err(EINVAL) };
        let source = crate::fuse::backing(&target).ok_or(ENODEV)?;
        self.umount_fuse(&target);
        self.bind_mount(&source, &target)?;
        c.borrow_mut().mounted()?;
        self.fuse_mounts.borrow_mut().push((target, c.clone()));
        Ok(())
    }

    /// `what` happened to `real`: tell who watches it.
    fn tell(&self, real: &str, what: u32, cookie: u32) {
        if under(real, MEDIA) && !real.contains(TEMP) {
            crate::watch::tell(&self.watchers, real, what, cookie);
        }
    }

    /// `inotify_add_watch`.
    pub fn watch(&self, fd: i64, gpath: &str, mask: u32) -> Result<i64, i64> {
        let Node::Watch(q) = &self.fd(fd)?.node else { return Err(EINVAL) };
        let real = self.walk(gpath, true)?;
        self.stat_path(&real)?;
        Ok(q.borrow_mut().add(real, mask) as i64)
    }

    /// `inotify_rm_watch`.
    pub fn unwatch(&self, fd: i64, watch: i32) -> Result<i64, i64> {
        let Node::Watch(q) = &self.fd(fd)?.node else { return Err(EINVAL) };
        let r = q.borrow_mut().remove(watch);
        r.map(|_| 0)
    }

    /// Does `gpath` lead into shared storage (not by its hidden name)?
    pub fn shared(&self, gpath: &str) -> bool {
        !under(gpath, MEDIA) && !self.fuse_mounts.borrow().is_empty() && self.walk(gpath, true).is_ok_and(|r| under(&r, MEDIA))
    }

    /// Is `fd` a file or directory in shared storage?
    pub fn in_media(&self, fd: i64) -> bool {
        self.fd(fd).is_ok_and(|f| matches!(f.node, Node::File(_) | Node::Dir(..)) && under(&f.path, MEDIA))
    }

    /// umount2(2) of shared storage; false if there is none at `target`.
    pub fn umount_fuse(&self, target: &str) -> bool {
        let target = normalize("/", target);
        let mut l = self.fuse_mounts.borrow_mut();
        let Some(i) = l.iter().position(|m| m.0 == target) else { return false };
        l.remove(i).1.borrow_mut().unmounted();
        self.binds.borrow_mut().remove(&target);
        self.forget_walks();
        true
    }

    /// umount2(2) of such a mount; false if there is none at `target`.
    pub fn umount_loop(&self, target: &str) -> bool {
        let target = normalize("/", target);
        let mut l = self.loop_mounts.borrow_mut();
        let Some(i) = l.iter().rposition(|m| m.1 == target) else { return false };
        l.remove(i);
        if self.binds.borrow_mut().remove(&target).is_some() {
            self.forget_walks();
        }
        true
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
            f.shown()
        };
        Ok(normalize(&base, path))
    }

    fn install(&mut self, fd: Fd, min: usize) -> Result<i64, i64> {
        let slot = (min..self.fds.len()).find(|&i| self.fds[i].is_none());
        let i = match slot {
            Some(i) => i,
            None => {
                if self.fds.len().max(min) >= MAX_FDS {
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
        let fd = self.open_path(gpath.clone(), flags)?;
        // Android checks that a file's real name (realpath) is one of an app's.
        let f = self.fd_mut(fd)?;
        if under(&f.path, MEDIA) && !under(&gpath, MEDIA) {
            let at = ["/mnt/pass_through/0/emulated", "/mnt/user/0/emulated"];
            f.via = Some(at.into_iter().find(|at| under(&gpath, at)).unwrap_or("/storage/emulated"));
        }
        Ok(fd)
    }

    fn open_path(&mut self, gpath: String, flags: u64) -> Result<i64, i64> {
        if flags & O_TMPFILE != 0 {
            return self.open_temp(&gpath, flags & !(O_TMPFILE | O_DIRECTORY));
        }
        let cloexec = flags & O_CLOEXEC != 0;
        let nofollow = flags & O_NOFOLLOW != 0;
        // The path the file really has: symlinks resolved inside the guest.
        let gpath = self.walk(&gpath, !nofollow)?;
        if let Some(b) = crate::binder::open(&self.binder, &gpath) {
            return self.install(Fd { node: Node::Binder(b), path: gpath, flags, cloexec, via: None }, 0);
        }
        if let (crate::props::AREA_PATH, Some(p)) = (gpath.as_str(), &self.props) {
            // The property area, mapped read-only by every process.
            let node = Node::Shm(p.borrow().area(), Rc::new(Cell::new(0)));
            return self.install(Fd { node, path: gpath, flags, cloexec, via: None }, 0);
        }
        if gpath == "/dev/goldfish_sync" {
            return self.install(Fd { node: Node::Sync(0), path: gpath, flags, cloexec, via: None }, 0);
        }
        if gpath == "/dev/goldfish_address_space" {
            let node = Node::AddrSpace(crate::gpu::AddrSpace::new(self.gpu.borrow().shared.clone()));
            return self.install(Fd { node, path: gpath, flags, cloexec, via: None }, 0);
        }
        if let Some(kind) = crate::input::kind(&gpath) {
            crate::input::set_gain(self.read_file("/system/build.prop").ok().and_then(|b| crate::linux::sdk_level(&String::from_utf8_lossy(&b))));
            return self.install(Fd { node: Node::Input(crate::input::open(kind)), path: gpath, flags, cloexec, via: None }, 0);
        }
        if gpath == "/dev/ptmx" || gpath == "/dev/pts/ptmx" {
            let (master, pty) = crate::ipc::Pty::new();
            let n = {
                let mut l = self.ptys.borrow_mut();
                let n = l.iter().position(|p| p.hung_up()).unwrap_or(l.len());
                if n == l.len() {
                    l.push(pty);
                } else {
                    l[n] = pty;
                }
                n
            };
            return self.install(Fd { node: Node::Sock(master), path: format!("/dev/ptmx:{n}"), flags, cloexec, via: None }, 0);
        }
        if let Some(n) = pts(&gpath) {
            let slave = self.ptys.borrow_mut().get_mut(n).filter(|p| !p.hung_up()).map(|p| p.slave());
            return self.install(Fd { node: Node::Sock(slave.ok_or(ENOENT)?), path: gpath, flags, cloexec, via: None }, 0);
        }
        if let Some(dev) = self.mapper_dev(&gpath) {
            return self.install(Fd { node: Node::Mapper(dev), path: gpath, flags, cloexec, via: None }, 0);
        }
        if let Some(dev) = crate::loopdev::device(&gpath) {
            return self.install(Fd { node: Node::Loop(dev), path: gpath, flags, cloexec, via: None }, 0);
        }
        if gpath == crate::bt::PATH {
            let node = Node::Bt(crate::bt::Controller::new());
            return self.install(Fd { node, path: gpath, flags, cloexec, via: None }, 0);
        }
        if crate::snd::is(&gpath) {
            let node = Node::Snd(crate::snd::open(&gpath));
            return self.install(Fd { node, path: gpath, flags, cloexec, via: None }, 0);
        }
        if gpath == crate::fuse::PATH {
            let node = Node::Fuse(crate::fuse::Fuse::new());
            return self.install(Fd { node, path: gpath, flags, cloexec, via: None }, 0);
        }
        if gpath == "/dev/tun" {
            let node = Node::Tun(crate::netlink::Tun::new(self.net.clone()));
            return self.install(Fd { node, path: gpath, flags, cloexec, via: None }, 0);
        }
        if is_gpu_pipe(&gpath) {
            let node = Node::Gpu(crate::gpu::Conn::new(self.gpu.clone()));
            return self.install(Fd { node, path: gpath, flags, cloexec, via: None }, 0);
        }
        if let Some("cpu" | "io" | "memory") = gpath.strip_prefix("/proc/pressure/") {
            // What is written is a trigger, to be polled: it never fires.
            let node = Node::Txn(Rc::new(RefCell::new(PRESSURE.into())), |_| PRESSURE.into());
            return self.install(Fd { node, path: gpath, flags, cloexec, via: None }, 0);
        }
        if is_ashmem(&gpath) {
            // Android shared memory: a fresh region, sized by ioctl.
            let node = Node::Shm(Shm::new(0, ""), Rc::new(Cell::new(0)));
            return self.install(Fd { node, path: "/dev/ashmem".into(), flags, cloexec, via: None }, 0);
        }
        if let Some(dev) = device(&gpath) {
            return self.install(Fd { node: Node::Dev(dev), path: gpath, flags, cloexec, via: None }, 0);
        }
        if let Some(data) = self.overlaid(&gpath) {
            return match flags {
                f if f & (O_ACCMODE | O_TRUNC) != 0 => Err(EROFS),
                f if f & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL => Err(EEXIST),
                f if f & O_DIRECTORY != 0 => Err(ENOTDIR),
                _ => self.open_bytes(&gpath, data.data, flags),
            };
        }
        let host = self.map(&gpath)?;
        let known = self.known_stat(&gpath);
        if flags & O_CREAT == 0 && matches!(known, Some(Err(ENOENT))) {
            return Err(ENOENT);
        }
        if nofollow && self.host_link(&gpath)?.is_some() {
            return Err(ELOOP);
        }
        let known_dir = matches!(&known, Some(Ok(st)) if st.is_dir());
        if cfg!(windows) && flags & (O_ACCMODE | O_CREAT | O_TRUNC | O_DIRECTORY) == 0 && !known_dir && !read_only_fs(&gpath) {
            // Most opens: an existing file, to read. Windows refuses to
            // open a directory this way, so one call tells all there is
            // to know (only a directory needs the checks below).
            let op = crate::hv::stats::file_op("open", &gpath);
            let f = File::open(&host);
            drop(op);
            match f.map_err(|e| io_errno(&e)) {
                Ok(f) => return self.install(Fd { node: Node::File(self.opened(&gpath, f, false)), path: gpath, flags, cloexec, via: None }, 0),
                Err(ENOENT) => {
                    self.learn(&gpath, Err(ENOENT));
                    return Err(ENOENT);
                }
                Err(_) => {}
            }
        }
        let mut exists = true;
        let is_dir = if read_only_fs(&gpath) {
            match self.host_stat(&gpath) {
                Ok(st) if st.is_dir() => true,
                Ok(_) if flags & O_ACCMODE != 0 => return Err(EROFS),
                Ok(st) => {
                    if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
                        return Err(EEXIST);
                    }
                    if flags & O_DIRECTORY != 0 {
                        return Err(ENOTDIR);
                    }
                    if let Some(o) = self.image(&gpath, &st)? {
                        return self.install(Fd { node: Node::Image(o, Rc::new(Cell::new(0))), path: gpath, flags, cloexec, via: None }, 0);
                    }
                    false
                }
                Err(e) => return Err(if flags & O_CREAT != 0 && e == ENOENT { EROFS } else { e }),
            }
        } else {
            let st = known.unwrap_or_else(|| self.ask_stat(&gpath));
            exists = st.is_ok();
            st.is_ok_and(|st| st.is_dir())
        };
        let node = if is_dir {
            if flags & O_ACCMODE != 0 {
                return Err(EISDIR);
            }
            Node::Dir(None, 0)
        } else {
            if flags & O_DIRECTORY != 0 {
                return Err(if exists { ENOTDIR } else { ENOENT });
            }
            let acc = flags & O_ACCMODE;
            let mut o = OpenOptions::new();
            o.read(acc != 1).write(acc != 0).append(flags & O_APPEND != 0);
            if flags & O_CREAT != 0 {
                self.changed(&gpath, false);
                if acc == 0 {
                    // O_CREAT with read-only access (Rust won't create
                    // without write access): create it first if needed.
                    let created = OpenOptions::new().write(true).create_new(true).open(&host);
                    match created {
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && flags & O_EXCL != 0 => return Err(EEXIST),
                        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(io_errno(&e)),
                        _ => {}
                    }
                } else if flags & O_EXCL != 0 {
                    o.create_new(true);
                } else {
                    o.create(true);
                }
            }
            if flags & O_TRUNC != 0 && acc != 0 {
                o.truncate(true);
            }
            let op = crate::hv::stats::file_op("openw", &gpath);
            let f = o.open(&host).map_err(|e| io_errno(&e))?;
            drop(op);
            if flags & O_CREAT != 0 && !exists {
                self.tell(&gpath, crate::watch::CREATE, 0);
            }
            Node::File(self.opened(&gpath, f, acc != 0))
        };
        self.install(Fd { node, path: gpath, flags, cloexec, via: None }, 0)
    }

    /// `O_TMPFILE`: a file without a name in `dir`.
    fn open_temp(&mut self, dir: &str, flags: u64) -> Result<i64, i64> {
        if flags & O_ACCMODE == 0 {
            return Err(EINVAL);
        }
        if !self.stat_path(dir)?.is_dir() {
            return Err(ENOTDIR);
        }
        let mut n = 0;
        loop {
            let path = format!("{dir}/{TEMP}{n}");
            match self.open(AT_FDCWD, &path, flags | O_CREAT | O_EXCL) {
                Err(EEXIST) => n += 1,
                Err(e) => return Err(e),
                Ok(fd) => {
                    let real = self.fd(fd)?.path.clone();
                    let host = self.map(&real)?;
                    if let Node::File(h) = &mut self.fds[fd as usize].as_mut().unwrap().node {
                        h.temp = Some(Rc::new(TempName(host)));
                    }
                    return Ok(fd);
                }
            }
        }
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
            Node::Txn(b, f) => Node::Txn(b.clone(), *f),
            Node::Timer(t) => Node::Timer(t.clone()),
            Node::Signal(s) => Node::Signal(s.clone()),
            Node::Bpf(o) => Node::Bpf(o.clone()),
            Node::Pid(p, e) => Node::Pid(*p, e.clone()),
            Node::CgroupProcs(r, d, p) => Node::CgroupProcs(r, d.clone(), *p),
            Node::Inet(f, t) => Node::Inet(*f, *t),
            Node::Net(n) => Node::Net(n.clone()),
            Node::Gpu(c) => Node::Gpu(c.clone()),
            Node::Tun(t) => Node::Tun(t.clone()),
            Node::Bt(c) => Node::Bt(c.clone()),
            Node::Snd(c) => Node::Snd(c.clone()),
            Node::Fuse(c) => Node::Fuse(c.clone()),
            Node::Watch(c) => Node::Watch(c.clone()),
            Node::Input(c) => Node::Input(c.clone()),
            Node::Loop(k) => Node::Loop(*k),
            Node::Mapper(k) => Node::Mapper(*k),
            Node::AddrSpace(s) => Node::AddrSpace(s.clone()),
            Node::Sync(t) => Node::Sync(*t),
            Node::Epoll(e) => Node::Epoll(e.clone()),
            Node::Shm(s, pos) => Node::Shm(s.clone(), pos.clone()),
            Node::Image(s, pos) => Node::Image(s.clone(), pos.clone()),
            Node::Binder(b) => Node::Binder(b.clone()),
            Node::File(h) => Node::File(h.try_clone().map_err(|e| io_errno(&e))?),
            Node::Dir(e, p) => Node::Dir(e.clone(), *p),
        };
        Ok(Fd { node, path: f.path.clone(), flags: f.flags, cloexec, via: f.via })
    }

    /// The descriptor table a `fork`ed child inherits.
    /// What kind of file `fd` is (for profiles).
    pub fn kind(&self, fd: i64) -> &'static str {
        match self.fd(fd).map(|f| &f.node) {
            Ok(Node::Stdin | Node::Stdout | Node::Stderr) => "std",
            Ok(Node::Dev(_)) => "dev",
            Ok(Node::Pipe(_)) => "pipe",
            Ok(Node::Sock(_)) => "sock",
            Ok(Node::File(_) | Node::Image(..)) => "file",
            Ok(Node::Gpu(_)) => "gpu",
            Ok(Node::Event(_)) => "event",
            Ok(Node::Shm(..)) => "shm",
            Ok(_) => "other",
            Err(_) => "bad",
        }
    }

    /// A copy of the descriptor table (for a thread made without
    /// `CLONE_FILES`, which gets its own).
    pub fn copy_fds(&self) -> Result<Vec<Option<Fd>>, i64> {
        self.fds.iter().map(|f| f.as_ref().map(|f| Self::copy_fd(f, f.cloexec)).transpose()).collect()
    }

    /// Swap the descriptor table with `other` (switching to or from a
    /// thread with its own table).
    pub fn swap_fds(&mut self, other: &mut Vec<Option<Fd>>) {
        std::mem::swap(&mut self.fds, other);
    }

    pub fn fork(&self) -> Result<Vfs, i64> {
        let fds = self.fds.iter().map(|f| f.as_ref().map(|f| Self::copy_fd(f, f.cloexec)).transpose()).collect::<Result<_, _>>()?;
        Ok(self.sharing(fds))
    }

    /// The same file system and services with no descriptors: enough to
    /// load a program (`execve` only keeps the image it builds).
    pub fn view(&self) -> Vfs {
        self.sharing(Vec::new())
    }

    fn sharing(&self, fds: Vec<Option<Fd>>) -> Vfs {
        Vfs {
            root: self.root.clone(),
            own: self.own.clone(),
            cwd: self.cwd.clone(),
            fds,
            rng: self.rng ^ 0x9e37_79b9,
            clock: self.clock.clone(),
            sockets: self.sockets.clone(),
            binder: self.binder.clone(),
            props: self.props.clone(),
            logd: self.logd.clone(),
            mounts: self.mounts.clone(),
            socket_files: self.socket_files.clone(),
            page_cache: self.page_cache.clone(),
            link_cache: self.link_cache.clone(),
            binds: self.binds.clone(),
            loops: self.loops.clone(),
            ptys: self.ptys.clone(),
            mapper: self.mapper.clone(),
            loop_mounts: self.loop_mounts.clone(),
            fuse_mounts: self.fuse_mounts.clone(),
            watchers: self.watchers.clone(),
            ro_stats: self.ro_stats.clone(),
            ro_dirs: self.ro_dirs.clone(),
            stats: self.stats.clone(),
            writers: self.writers.clone(),
            walks: self.walks.clone(),
            mode: self.mode,
            stale: self.stale.clone(),
            overlay: self.overlay,
            pack: self.pack.clone(),
            xattrs: self.xattrs.clone(),
            meta: self.meta.clone(),
            bpf_pins: self.bpf_pins.clone(),
            kernel: self.kernel.clone(),
            cgroups: self.cgroups.clone(),
            netfilter: self.netfilter.clone(),
            net: self.net.clone(),
            gpu: self.gpu.clone(),
            links: self.links.clone(),
        }
    }

    /// Close every descriptor marked close-on-exec (at `execve`).
    pub fn close_on_exec(&mut self) {
        for f in &mut self.fds {
            if f.as_ref().is_some_and(|f| f.cloexec) {
                *f = None;
            }
        }
    }

    /// The sound device behind `fd`.
    pub fn snd(&self, fd: i64) -> Option<crate::snd::Ref> {
        match &self.fd(fd).ok()?.node {
            Node::Snd(c) => Some(c.clone()),
            _ => None,
        }
    }

    /// What `fd`'s readiness depends on.
    pub fn ready_of(&self, fd: i64) -> Result<Ready, i64> {
        Ok(match &self.fd(fd)?.node {
            Node::Pipe(e) => e.ready(),
            Node::Sock(s) => s.ready(),
            Node::Event(e) | Node::Pid(_, e) => Ready::Event(e.clone()),
            // A ring buffer no program writes to never has anything.
            Node::Bpf(crate::bpf::Obj::Map(m)) if m.borrow().ring.is_some() => {
                thread_local!(static NEVER: Rc<RefCell<EventFd>> = EventFd::new(0, false));
                Ready::Event(NEVER.with(Rc::clone))
            }
            Node::Txn(..) | Node::Bpf(_) | Node::CgroupProcs(..) => Ready::Always,
            Node::Inet(..) => Ready::Unconnected,
            Node::Net(n) => Ready::Net(n.clone()),
            Node::Gpu(c) => Ready::Gpu(c.clone()),
            Node::Tun(_) => Ready::Unconnected, // (nothing to read, ever)
            Node::Bt(c) => Ready::Bt(c.clone()),
            Node::Fuse(c) => Ready::Fuse(c.clone()),
            Node::Watch(c) => Ready::Watch(c.clone()),
            Node::Input(c) => Ready::Input(c.clone()),
            Node::Loop(_) | Node::Mapper(_) => Ready::Always,
            Node::Snd(c) => Ready::Snd(c.clone(), self.clock.clone()),
            Node::AddrSpace(_) | Node::Sync(_) => Ready::Always,
            Node::Timer(t) => Ready::Timer(t.clone()),
            Node::Signal(s) => Ready::Signal(s.clone()),
            Node::Epoll(e) => Ready::Epoll(e.clone()),
            Node::Binder(b) => Ready::Binder(b.ctx.clone(), b.proc, None),
            Node::Stdin | Node::Stdout | Node::Stderr | Node::Dev(_) | Node::Shm(..) | Node::File(_) | Node::Image(..) | Node::Dir(..) => Ready::Always,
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
        let r = self.install(Fd { node: Node::Pipe(PipeEnd::new(&p, false)), path: "pipe:".into(), flags: nb, cloexec, via: None }, 0)?;
        let w = self.install(Fd { node: Node::Pipe(PipeEnd::new(&p, true)), path: "pipe:".into(), flags: 1 | nb, cloexec, via: None }, 0)?;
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
            Node::Dev(Dev::Null | Dev::Kmsg | Dev::Heap) => Ok(0),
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
            Node::Txn(b, _) => {
                let mut b = b.borrow_mut();
                let n = b.len().min(buf.len());
                buf[..n].copy_from_slice(&b[..n]);
                b.drain(..n);
                Ok(n)
            }
            Node::Timer(t) => t.borrow_mut().read(buf, nb),
            Node::Signal(s) => s.borrow_mut().read(buf, nb),
            Node::Epoll(_) | Node::Binder(_) | Node::Bpf(_) | Node::Pid(..) | Node::CgroupProcs(..) => Err(EINVAL),
            Node::Inet(..) => Err(if nb { EAGAIN } else { ENOTCONN }),
            Node::Net(n) => n.borrow_mut().recv(buf, false).map(|r| r.0.min(buf.len())).map_err(|e| if e == EAGAIN && !nb { EBLOCK } else { e }),
            Node::Gpu(c) => c.borrow_mut().read(buf),
            Node::Tun(t) if t.name().is_none() => Err(77), // EBADFD
            Node::Tun(_) => Err(if nb { EAGAIN } else { EBLOCK }),
            Node::Bt(c) => c.borrow_mut().read(buf).map_err(|e| if nb { e } else { EBLOCK }),
            Node::Fuse(c) => c.borrow_mut().read(buf).map_err(|e| if e == EAGAIN && !nb { EBLOCK } else { e }),
            Node::Watch(c) => c.borrow_mut().read(buf).map_err(|e| if e == EAGAIN && !nb { EBLOCK } else { e }),
            Node::Loop(_) | Node::Mapper(_) | Node::Snd(_) => Err(EINVAL),
            Node::Input(c) => c.borrow_mut().read(buf).map_err(|e| if e == EAGAIN && !nb { EBLOCK } else { e }),
            Node::AddrSpace(_) | Node::Sync(_) => Err(EINVAL),
            Node::Shm(s, pos) | Node::Image(s, pos) => {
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
            Node::Shm(s, _) | Node::Image(s, _) => Ok(s.borrow().read_at(off as usize, buf)),
            Node::Dir(..) => Err(EISDIR),
            _ => Err(ESPIPE),
        }
    }

    pub fn write<'a>(&mut self, fd: i64, data: &'a [u8]) -> Result<WriteTo<'a>, i64> {
        self.write_ext(fd, data, false)
    }

    /// `write`, or `send` with MSG_DONTWAIT when `dontwait` is set.
    pub fn write_ext<'a>(&mut self, fd: i64, data: &'a [u8], dontwait: bool) -> Result<WriteTo<'a>, i64> {
        let cgroups = self.cgroups.clone();
        let own_logd = self.logd.is_some();
        if let Some((protocol, port)) = self.netlink_of(fd) {
            let replies = self.net.borrow_mut().request(protocol, port, data);
            if let Node::Sock(Sock::Connected { tx: Some(tx), .. }) = &self.fd(fd)?.node {
                for r in replies {
                    // (A reader that never reads loses the rest.)
                    let _ = tx.write(&r, true);
                }
            }
            return Ok(WriteTo::Done(data.len() as i64));
        }
        let f = self.fd_mut(fd)?;
        if f.flags & O_ACCMODE == 0 && matches!(f.node, Node::File(_) | Node::Dev(_)) {
            return Err(EBADF);
        }
        let nb = dontwait || f.flags & O_NONBLOCK != 0;
        let done = |r: Result<usize, i64>| r.map(|n| WriteTo::Done(n as i64));
        match &mut f.node {
            Node::Stdout | Node::Stderr => Ok(WriteTo::Out(data)),
            Node::Stdin | Node::Dir(..) | Node::Image(..) | Node::Epoll(_) | Node::Timer(_) | Node::Signal(_) => Err(EBADF),
            Node::Binder(_) | Node::Bpf(_) | Node::Pid(..) => Err(EINVAL),
            Node::Inet(..) => Err(ENOTCONN),
            Node::Net(n) => done(crate::inet::send(n, data).map_err(|e| if e == EAGAIN && !nb { EBLOCK } else { e })),
            Node::CgroupProcs(root, dir, me) => {
                let text = String::from_utf8_lossy(data);
                let mut m = cgroups.borrow_mut();
                for w in text.split_whitespace() {
                    let pid: u64 = w.parse().map_err(|_| EINVAL)?;
                    m.join(root, if pid == 0 { *me } else { pid }, dir);
                }
                Ok(WriteTo::Done(data.len() as i64))
            }
            Node::Dev(d) => {
                if *d == Dev::Kmsg {
                    // "<priority>text": print the text.
                    let s = String::from_utf8_lossy(data);
                    let s = s.trim_end();
                    let s = s.strip_prefix('<').and_then(|r| r.split_once('>')).map_or(s, |(_, t)| t);
                    // libselinux reports each unknown class on every check
                    // (no policy is loaded): once per class is enough.
                    thread_local!(static SEEN: RefCell<std::collections::HashSet<String>> = RefCell::default());
                    if !(s.contains("Unknown class ") && !SEEN.with(|h| h.borrow_mut().insert(s.to_string()))) {
                        crate::logd::print(format!("[kmsg] {s}\n"));
                    }
                }
                Ok(WriteTo::Done(data.len() as i64))
            }
            Node::Pipe(e) if !e.write => Err(EBADF),
            Node::Pipe(e) => done(e.write(data, nb)),
            Node::Sock(s) => {
                if matches!(s, Sock::Connected { peer: Some(p), .. } if p == crate::logd::SOCKET_PATH) && !own_logd {
                    crate::logd::echo(data);
                }
                done(s.write(data, nb))
            }
            Node::Event(e) => done(e.borrow_mut().write(data, nb)),
            Node::Txn(b, f) => {
                *b.borrow_mut() = f(data);
                Ok(WriteTo::Done(data.len() as i64))
            }
            Node::Gpu(c) => c.borrow_mut().write(data).map(|n| WriteTo::Done(n as i64)),
            Node::Tun(t) if t.name().is_none() => Err(77), // EBADFD
            Node::Tun(_) => Ok(WriteTo::Done(data.len() as i64)),
            Node::Bt(c) => Ok(WriteTo::Done(c.borrow_mut().write(data) as i64)),
            Node::Fuse(c) => done(c.borrow_mut().write(data)),
            Node::Watch(_) => Err(EBADF),
            Node::Input(_) => Ok(WriteTo::Done(data.len() as i64)), // (LEDs: there are none)
            Node::Loop(_) | Node::Mapper(_) | Node::Snd(_) => Err(EINVAL),
            Node::AddrSpace(_) | Node::Sync(_) => Err(EINVAL),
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
            Node::Image(..) => Err(EBADF),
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
            Node::Shm(s, pos) | Node::Image(s, pos) => {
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
        Ok(Self::stat_of(gpath, &fs::metadata(host).map_err(|e| io_errno(&e))?))
    }

    fn stat_of(gpath: &str, md: &fs::Metadata) -> Stat {
        let mtime = md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
        // Windows has no exec bit: report regular files as executable.
        let mode = if md.is_dir() { S_IFDIR | 0o755 } else { S_IFREG | 0o755 };
        Stat { ino: ino(gpath), mode, size: if md.is_dir() { 4096 } else { md.len() }, mtime, rdev: 0, ..Default::default() }
    }

    pub fn stat_path(&self, gpath: &str) -> Result<Stat, i64> {
        let real = self.walk(gpath, true)?;
        let binder = matches!(real.strip_prefix("/dev/").map(|r| r.strip_prefix("binderfs/").unwrap_or(r)), Some("binder" | "hwbinder" | "vndbinder"));
        if device(&real).is_some() || binder || is_ashmem(&real) || is_gpu_pipe(&real) || real == "/dev/goldfish_address_space" || real == "/dev/goldfish_sync" || real == crate::bt::PATH || crate::snd::is(&real) || real == crate::fuse::PATH || real == "/dev/tun" || crate::input::kind(&real).is_some() {
            return Ok(Stat { ino: ino(&real), mode: S_IFCHR | 0o666, size: 0, mtime: 0, rdev: 0x103, ..Default::default() });
        }
        if real == "/dev/ptmx" || pts(&real).is_some_and(|n| self.ptys.borrow().get(n).is_some_and(|p| !p.hung_up())) {
            let rdev = pts(&real).map_or(5 << 8 | 2, |n| 136 << 8 | n as u64);
            return Ok(Stat { ino: ino(&real), mode: S_IFCHR | 0o620, size: 0, mtime: 0, rdev, ..Default::default() });
        }
        if let Some(dev) = self.mapper_dev(&real) {
            let (kind, rdev) = dev.map_or((S_IFCHR, 10 << 8 | 236), |k| (0o060000, 253 << 8 | k as u64));
            return Ok(Stat { ino: ino(&real), mode: kind | 0o600, size: 0, mtime: 0, rdev, ..Default::default() });
        }
        if let Some(dev) = crate::loopdev::device(&real) {
            // (Block devices have major number 7, the control is 10:237.)
            let (kind, rdev) = dev.map_or((S_IFCHR, 10 << 8 | 237), |k| (0o060000, 7 << 8 | k as u64));
            return Ok(Stat { ino: ino(&real), mode: kind | 0o600, size: 0, mtime: 0, rdev, ..Default::default() });
        }
        if self.socket_files.borrow().contains_key(&real) {
            self.host_stat(&real)?;
            return Ok(Stat { ino: ino(&real), mode: S_IFSOCK | 0o666, size: 0, mtime: 0, rdev: 0, ..Default::default() });
        }
        if real == crate::props::AREA_PATH && self.props.is_some() {
            return Ok(Stat { ino: ino(&real), mode: S_IFREG | 0o444, size: 128 * 1024, mtime: 0, rdev: 0, ..Default::default() });
        }
        self.host_stat(&real).map(|st| self.with_meta(&real, st))
    }

    /// The host file's `stat` for guest path `real` (symlinks resolved),
    /// cached for good on the read-only partitions, elsewhere until it
    /// changes (see `stats`).
    fn host_stat(&self, real: &str) -> Result<Stat, i64> {
        if !read_only_fs(real) {
            return self.known_stat(real).unwrap_or_else(|| self.ask_stat(real));
        }
        if let Some(data) = self.overlaid(real) {
            return Ok(Stat { size: data.data.len() as u64, mtime: data.mtime, ..Self::file_stat(real) });
        }
        if let Some(r) = self.ro_stats.borrow().get(real) {
            return r.clone();
        }
        let listed = match self.listed(real) {
            Listed::Absent => Some(Err(ENOENT)),
            Listed::File(st) => Some(Ok(st)),
            Listed::Dir | Listed::Unsure => None,
        };
        let r = match listed {
            Some(r) if self.mode == CacheMode::On => r,
            known => {
                let _op = crate::hv::stats::file_op("stat", real);
                let r = Self::stat_host(real, &self.map(real)?);
                if let Some(k) = known.filter(|k| *k != r) {
                    self.report_stale("listing", real, &k, &r);
                }
                r
            }
        };
        self.ro_stats.borrow_mut().insert(real.to_string(), r.clone());
        r
    }

    /// HyperFluid's own file at guest path `real`, if there is one.
    fn overlaid(&self, real: &str) -> Option<&'static crate::desktop::Own> {
        self.overlay.iter().find(|f| f.path == real)
    }

    /// The contents of `real`, a file on a read-only partition, from the
    /// system pack (None: there is no pack).
    fn image(&self, real: &str, st: &Stat) -> Result<Option<ShmRef>, i64> {
        let _op = crate::hv::stats::file_op("pack", real);
        let mut pack = self.pack.borrow_mut();
        let Some(p) = pack.as_mut() else { return Ok(None) };
        p.file(real, &self.map(real)?, st.size, st.mtime).map(Some).map_err(|e| io_errno(&e))
    }

    /// `st` with the owner and permissions the guest set on `gpath`.
    fn with_meta(&self, gpath: &str, mut st: Stat) -> Stat {
        if let Some(m) = self.meta.borrow().map.get(gpath) {
            (st.uid, st.gid) = m.owner;
            if let Some(p) = m.perm {
                st.mode = st.mode & !0o7777 | p;
            }
        } else if gpath == "/sys/fs/bpf" {
            // The BPF filesystem's root, as mounted: sticky, open to all.
            st.mode = st.mode & !0o7777 | 0o1777;
        }
        st
    }

    /// `chown`/`chmod` on the file at guest path `gpath` (which exists):
    /// u32::MAX ids are left unchanged.
    pub fn set_meta(&self, gpath: &str, owner: Option<(u32, u32)>, perm: Option<u32>) -> Result<(), i64> {
        let real = self.walk(gpath, true)?;
        let keep = !self.in_mount(&real);
        let mut all = self.meta.borrow_mut();
        let mut m = all.map.get(&real).cloned().unwrap_or_default();
        m.keep = keep;
        if let Some((u, g)) = owner {
            if u != u32::MAX {
                m.owner.0 = u;
            }
            if g != u32::MAX {
                m.owner.1 = g;
            }
        }
        if let Some(p) = perm {
            m.perm = Some(p & 0o7777);
        }
        all.set(real, m);
        Ok(())
    }

    /// `lstat`: like [`Vfs::stat_path`], but a final symlink is reported itself.
    pub fn lstat_path(&self, gpath: &str) -> Result<Stat, i64> {
        let real = self.walk(gpath, false)?;
        if let Some(t) = self.links.borrow().get(&real) {
            return Ok(Stat { ino: ino(&real), mode: S_IFLNK | 0o777, size: t.len() as u64, mtime: 0, rdev: 0, ..Default::default() });
        }
        match self.host_link(&real)? {
            Some(t) => Ok(Stat { ino: ino(&real), mode: S_IFLNK | 0o777, size: t.len() as u64, mtime: 0, rdev: 0, ..Default::default() }),
            None => self.stat_path(&real),
        }
    }

    /// The target of the symlink at `gpath`, as stored (guest syntax).
    pub fn readlink(&self, gpath: &str) -> Result<String, i64> {
        let real = self.walk(gpath, false)?;
        if let Some(t) = self.links.borrow().get(&real) {
            return Ok(t.clone());
        }
        match self.host_link(&real)? {
            Some(t) => Ok(t),
            None => self.host_stat(&real).and(Err(EINVAL)),
        }
    }

    /// Create a symlink at `gpath` pointing to `target` (interpreted in the guest).
    /// Where the host can't make symlinks (Windows without Developer Mode
    /// or admin rights), the link goes in the guest's symlink table.
    pub fn symlink(&self, target: &str, gpath: &str) -> Result<(), i64> {
        let real = self.walk(gpath, false)?;
        let host = self.map(&real)?;
        if self.links.borrow().contains_key(&real) || self.host_link(&real)?.is_some() || self.host_stat(&real).is_ok() {
            return Err(EEXIST);
        }
        if !self.host_stat(&normalize(&real, "..")).is_ok_and(|s| s.is_dir()) {
            return Err(ENOENT);
        }
        self.changed(&real, false);
        self.forget_walks();
        #[cfg(unix)]
        let r = std::os::unix::fs::symlink(target, &host);
        #[cfg(windows)]
        let r = std::os::windows::fs::symlink_file(target.replace('/', "\\"), &host);
        match r {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::PermissionDenied || e.raw_os_error() == Some(1314) => {
                self.links.borrow_mut().insert(real.clone(), target.to_string());
                self.save_links(&real)
            }
            Err(e) => Err(io_errno(&e)),
        }
    }

    /// Write the symlink table: the link at `real` was made or removed.
    fn save_links(&self, real: &str) -> Result<(), i64> {
        let Some(root) = &self.root else { return Ok(()) };
        // Links inside per-run mounts (/dev) last only for the run.
        if self.in_mount(real) {
            return Ok(());
        }
        let text: String = self.links.borrow().iter().filter(|(p, _)| !self.in_mount(p)).map(|(p, t)| format!("{p} -> {t}\n")).collect();
        fs::write(self.own.as_ref().unwrap_or(root).join(SYMLINK_TABLE), text).map_err(|e| io_errno(&e))
    }

    /// Hard link `to` -> the file at `from`.
    pub fn link(&self, from: &str, to: &str, follow: bool) -> Result<(), i64> {
        let (from, to) = (self.walk(from, follow)?, self.walk(to, false)?);
        if from.rsplit('/').next().is_some_and(|n| n.starts_with(TEMP)) {
            // An O_TMPFILE file gets its name.
            if self.stat_path(&to).is_ok() || self.host_link(&to)?.is_some() {
                return Err(EEXIST);
            }
            return self.rename(&from, &to);
        }
        // The file now has two names: neither's `stat` is kept from here on.
        self.changed(&from, false);
        self.changed(&to, false);
        self.forget_walks();
        fs::hard_link(self.map(&from)?, self.map(&to)?).map_err(|e| io_errno(&e))
    }

    pub fn fstat(&self, fd: i64) -> Result<Stat, i64> {
        let f = self.fd(fd)?;
        match &f.node {
            Node::Pipe(_) => Ok(Stat { ino: 0x7000 + fd as u64, mode: S_IFIFO | 0o600, size: 0, mtime: 0, rdev: 0, ..Default::default() }),
            Node::Sock(_) if f.path.starts_with("/dev/pt") => Ok(Stat { ino: ino(&f.path), mode: S_IFCHR | 0o620, size: 0, mtime: 0, rdev: 136 << 8 | pty_of(&f.path).unwrap_or(0) as u64, ..Default::default() }),
            Node::Sock(_) | Node::Inet(..) | Node::Net(_) => Ok(Stat { ino: 0x7400 + fd as u64, mode: S_IFSOCK | 0o777, size: 0, mtime: 0, rdev: 0, ..Default::default() }),
            // Anonymous inodes: no file type bits, as on Linux.
            Node::Binder(_) => Ok(Stat { ino: 0x7e00 + fd as u64, mode: S_IFCHR | 0o666, size: 0, mtime: 0, rdev: 0x0a00, ..Default::default() }),
            Node::Event(_) | Node::Timer(_) | Node::Signal(_) | Node::Epoll(_) | Node::Txn(..) | Node::Bpf(_) | Node::Pid(..) | Node::CgroupProcs(..) | Node::Sync(1..) => Ok(Stat { ino: 0x7800 + fd as u64, mode: 0o600, size: 0, mtime: 0, rdev: 0, ..Default::default() }),
            Node::Stdin | Node::Stdout | Node::Stderr => {
                Ok(Stat { ino: 3 + fd as u64, mode: S_IFCHR | 0o620, size: 0, mtime: 0, rdev: 0x8800, ..Default::default() })
            }
            // An ashmem region is the device file, as on Linux: libcutils
            // checks for a character device (with the device's number)
            // before using it.
            Node::Shm(..) if f.path == "/dev/ashmem" => Ok(Stat { ino: ino(&f.path), mode: S_IFCHR | 0o666, size: 0, mtime: 0, rdev: 0x103, ..Default::default() }),
            Node::Shm(s, _) => {
                // Read-only: the property area (bionic refuses one others
                // could write) and generated files (init refuses writable
                // property files).
                let sealed = s.borrow().seals & F_SEAL_WRITE != 0 && !f.path.starts_with("/memfd:");
                let perm = if f.path == crate::props::AREA_PATH || sealed { 0o444 } else { 0o777 };
                // (A generated file is the same one by path: bionic's
                // realpath compares the two.)
                let ino = if sealed { ino(&f.path) } else { 0x7c00 + fd as u64 };
                Ok(Stat { ino, mode: S_IFREG | perm, size: s.borrow().len() as u64, mtime: 0, rdev: 0, ..Default::default() })
            }
            Node::File(h) => {
                let _op = crate::hv::stats::file_op("fstat", &f.path);
                let md = h.metadata().map_err(|e| io_errno(&e))?;
                let mtime = md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
                Ok(self.with_meta(&f.path, Stat { ino: ino(&f.path), mode: S_IFREG | 0o755, size: md.len(), mtime, rdev: 0, ..Default::default() }))
            }
            Node::Dir(Some(_), _) if f.path.starts_with("/proc/") => Ok(Self::dir_stat(&f.path)),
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
            // (only the first call reads the directory)
            let first = matches!(f.node, Node::Dir(None, _));
            (f.path.clone(), if first { self.host(&f.path, true).ok() } else { None })
        };
        let (links, overlay) = (self.links.clone(), self.overlay);
        let f = self.fd_mut(fd)?;
        let Node::Dir(entries, pos) = &mut f.node else { unreachable!() };
        if entries.is_none() {
            let (gpath, hpath) = &host;
            let _op = crate::hv::stats::file_op("list", gpath);
            let parent = normalize(gpath, "..");
            let mut v = vec![(ino(gpath), 4u8, ".".to_string()), (ino(&parent), 4, "..".to_string())];
            if let Some(h) = hpath {
                let mut names: Vec<_> = fs::read_dir(h)
                    .map_err(|e| io_errno(&e))?
                    .filter_map(|e| e.ok())
                    .map(|e| {
                        let name = guest_name(&e.file_name().to_string_lossy());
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
                names.retain(|n| n.2 != SYMLINK_TABLE && n.2 != META_TABLE && n.2 != crate::pack::NAME && n.2 != crate::shaders::NAME && n.2 != crate::desktop::MODE_FILE);
                for crate::desktop::Own { path: p, .. } in overlay {
                    if let Some(name) = p.strip_prefix(&prefix).filter(|n| !n.contains('/') && !names.iter().any(|o| o.2 == *n)) {
                        names.push((ino(p), 8, name.to_string()));
                    }
                }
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
        let real = self.walk(gpath, false)?;
        let host = self.map(&real)?;
        if self.binds.borrow().contains_key(&real) || matches!(self.known_stat(&real), Some(Ok(_))) {
            return Err(EEXIST);
        }
        let _op = crate::hv::stats::file_op("mkdir", &real);
        fs::create_dir(&host).map_err(|e| io_errno(&e))?;
        // A new cgroup comes with its control files.
        if let Some(root) = crate::cgroup::root_of(&real) {
            for (name, text) in crate::cgroup::control_files(root, real == root) {
                let _ = fs::write(host.join(name), text);
                self.changed(&format!("{real}/{name}"), false);
            }
        }
        self.changed(&real, false);
        self.tell(&real, crate::watch::CREATE | crate::watch::ISDIR, 0);
        Ok(())
    }

    /// Make sure a cgroup hierarchy's root has its control files (the
    /// mount point may already exist).
    pub fn cgroup_mounted(&self, gpath: &str) {
        let (Ok(real), Ok(host)) = (self.walk(gpath, true), self.host(gpath, true)) else { return };
        if let Some(root) = crate::cgroup::root_of(&real).filter(|r| *r == real) {
            self.changed(&real, true);
            for (name, text) in crate::cgroup::control_files(root, true) {
                if !host.join(name).exists() {
                    let _ = fs::write(host.join(name), text);
                }
            }
        }
    }

    /// binderfs, just mounted at `gpath`: the driver's features.
    pub fn binderfs_mounted(&self, gpath: &str) {
        let Ok(host) = self.host(gpath, true) else { return };
        let dir = host.join("features");
        if fs::create_dir(&dir).is_ok() {
            for f in crate::binder::FEATURES {
                let _ = fs::write(dir.join(f), "1\n");
            }
        }
        if let Ok(real) = self.walk(gpath, true) {
            self.changed(&real, true);
        }
    }

    /// Open a cgroup's `cgroup.procs`/`tasks` for writing by process `pid`.
    pub fn open_cgroup_procs(&mut self, gpath: &str, root: &'static str, dir: &str, pid: u64, flags: u64) -> Result<i64, i64> {
        let node = Node::CgroupProcs(root, dir.to_string(), pid);
        self.install(Fd { node, path: gpath.into(), flags: 1, cloexec: flags & O_CLOEXEC != 0, via: None }, 0) // O_WRONLY
    }

    pub fn unlink(&self, gpath: &str, dir: bool) -> Result<(), i64> {
        let real = self.walk(gpath, false)?;
        self.meta.borrow_mut().remove(&real);
        self.xattrs.borrow_mut().remove(&real);
        self.socket_files.borrow_mut().remove(&real);
        self.bpf_pins.borrow_mut().remove(&real);
        if self.links.borrow().contains_key(&real) {
            if dir {
                return Err(ENOTDIR);
            }
            self.changed(&real, false);
            self.links.borrow_mut().remove(&real);
            return self.save_links(&real);
        }
        let _op = crate::hv::stats::file_op("unlink", &real);
        let h = self.map(&real)?;
        let is_dir = self.host_link(&real)?.is_none() && self.host_stat(&real)?.is_dir();
        self.changed(&real, is_dir);
        if dir {
            if !is_dir {
                return Err(ENOTDIR);
            }
            if crate::cgroup::root_of(&real).is_some_and(|r| r != real) {
                // A cgroup holds only its control files (no subgroups).
                let entries: Vec<_> = fs::read_dir(&h).map_err(|e| io_errno(&e))?.flatten().collect();
                if entries.iter().any(|e| e.file_type().is_ok_and(|t| t.is_dir())) {
                    return Err(EBUSY);
                }
                for e in entries {
                    let _ = fs::remove_file(e.path());
                }
            }
            fs::remove_dir(h)
        } else {
            if is_dir {
                return Err(EISDIR);
            }
            fs::remove_file(h)
        }
        .map_err(|e| io_errno(&e))?;
        self.tell(&real, crate::watch::DELETE | if is_dir { crate::watch::ISDIR } else { 0 }, 0);
        Ok(())
    }

    pub fn rename(&self, from: &str, to: &str) -> Result<(), i64> {
        let (from, to) = (self.walk(from, false)?, self.walk(to, false)?);
        let (a, b) = (self.map(&from)?, self.map(&to)?);
        let is_dir = self.host_link(&from)?.is_none() && self.host_stat(&from)?.is_dir();
        let _op = crate::hv::stats::file_op("rename", &from);
        fs::rename(&a, &b).map_err(|e| io_errno(&e))?;
        self.changed(&from, is_dir);
        self.changed(&to, is_dir);
        let (kind, cookie) = (if is_dir { crate::watch::ISDIR } else { 0 }, crate::watch::cookie());
        self.tell(&from, crate::watch::MOVED_FROM | kind, cookie);
        self.tell(&to, crate::watch::MOVED_TO | kind, cookie);
        // A pinned BPF object moves with its name.
        let mut pins = self.bpf_pins.borrow_mut();
        if let Some(o) = pins.remove(&from) {
            pins.insert(to.clone(), o);
        }
        // Owners, modes and attributes move with the file (and a
        // directory's contents).
        let moved = |k: &String| k == &from || k.strip_prefix(&from).is_some_and(|r| r.starts_with('/'));
        let rekey = |k: &String| format!("{to}{}", &k[from.len()..]);
        let mut meta = self.meta.borrow_mut();
        meta.remove(&to);
        // (Only a directory needs a look through the whole table.)
        let keys: Vec<String> = if is_dir { meta.map.keys().filter(|k| moved(k)).cloned().collect() } else { vec![from.clone()] };
        for k in keys {
            if let Some(m) = meta.remove(&k) {
                meta.set(rekey(&k), m);
            }
        }
        drop(meta);
        let mut xattrs = self.xattrs.borrow_mut();
        xattrs.remove(&to);
        for k in xattrs.keys().filter(|k| moved(k)).cloned().collect::<Vec<_>>() {
            let v = xattrs.remove(&k).unwrap();
            xattrs.insert(rekey(&k), v);
        }
        Ok(())
    }

    /// A new descriptor for a BPF object.
    pub fn bpf_fd(&mut self, obj: crate::bpf::Obj, cloexec: bool) -> Result<i64, i64> {
        let name = match obj {
            crate::bpf::Obj::Map(_) => "anon_inode:bpf-map",
            crate::bpf::Obj::Prog(_) => "anon_inode:bpf-prog",
            crate::bpf::Obj::Link(_) => "anon_inode:bpf_link",
            crate::bpf::Obj::Btf(_) => "anon_inode:btf",
        };
        self.install_node(Node::Bpf(obj), name, if cloexec { O_CLOEXEC } else { 0 })
    }

    /// The BPF object open as `fd`.
    pub fn bpf_obj(&self, fd: i64) -> Result<crate::bpf::Obj, i64> {
        match &self.fd(fd)?.node {
            Node::Bpf(o) => Ok(o.clone()),
            _ => Err(EBADF),
        }
    }

    /// `BPF_OBJ_PIN`: name the object open as `fd` in the BPF filesystem.
    pub fn bpf_pin(&self, fd: i64, gpath: &str) -> Result<(), i64> {
        let obj = self.bpf_obj(fd)?;
        let real = self.walk(gpath, false)?;
        if !real.starts_with("/sys/fs/bpf/") {
            return Err(EPERM);
        }
        let host = self.host(&real, false)?;
        self.changed(&real, false);
        fs::OpenOptions::new().write(true).create_new(true).open(&host).map_err(|e| io_errno(&e))?;
        self.bpf_pins.borrow_mut().insert(real, obj);
        Ok(())
    }

    /// `BPF_OBJ_GET`: open a pinned object.
    pub fn bpf_get(&mut self, gpath: &str, cloexec: bool) -> Result<i64, i64> {
        let real = self.walk(gpath, true)?;
        let obj = self.bpf_pins.borrow().get(&real).cloned();
        match obj {
            Some(o) => self.bpf_fd(o, cloexec),
            None => Err(if self.stat_path(&real).is_ok() { EPERM } else { ENOENT }),
        }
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
        self.install(Fd { node, path: name.into(), flags: O_RDWR | (flags & O_NONBLOCK), cloexec, via: None }, 0)
    }

    pub fn eventfd(&mut self, initial: u64, flags: u64) -> Result<i64, i64> {
        const EFD_SEMAPHORE: u64 = 1;
        // (Chromium tries flags that don't exist, and stops if they work.)
        if flags & 0xffff_ffff & !(EFD_SEMAPHORE | O_NONBLOCK | O_CLOEXEC) != 0 {
            return Err(EINVAL);
        }
        self.install_node(Node::Event(EventFd::new(initial, flags & EFD_SEMAPHORE != 0)), "anon_inode:[eventfd]", flags)
    }

    /// A descriptor for process `pid` (always close-on-exec).
    pub fn pidfd(&mut self, pid: u64, end: Rc<RefCell<EventFd>>, flags: u64) -> Result<i64, i64> {
        self.install_node(Node::Pid(pid, end), "anon_inode:[pidfd]", O_CLOEXEC | flags)
    }

    /// Set a file's modification time (if the host keeps one for it).
    pub fn set_mtime(&self, gpath: &str, when: std::time::Duration) {
        let Ok(real) = self.walk(gpath, true) else { return };
        if let Some(f) = self.host_path(&real).and_then(|h| fs::OpenOptions::new().write(true).open(h).ok()) {
            let _ = f.set_modified(UNIX_EPOCH + when);
            self.changed(&real, false);
        }
    }

    /// `inotify_init1` (see [`crate::watch`]).
    pub fn inotify(&mut self, flags: u64) -> Result<i64, i64> {
        let q = crate::watch::open(&self.watchers);
        self.install_node(Node::Watch(q), "anon_inode:inotify", flags)
    }

    /// Open a transaction file (see [`Node::Txn`]).
    pub fn open_txn(&mut self, gpath: &str, answer: fn(&[u8]) -> Vec<u8>, flags: u64) -> Result<i64, i64> {
        let node = Node::Txn(Rc::new(RefCell::new(Vec::new())), answer);
        self.install(Fd { node, path: gpath.into(), flags: O_RDWR, cloexec: flags & O_CLOEXEC != 0, via: None }, 0)
    }

    /// `signalfd4`: a new one (`fd` -1), or a new mask for an existing one.
    pub fn signalfd(&mut self, fd: i64, mask: u64, flags: u64) -> Result<i64, i64> {
        if fd != -1 {
            return match &self.fd(fd)?.node {
                Node::Signal(s) => {
                    s.borrow_mut().mask = mask;
                    Ok(fd)
                }
                _ => Err(EINVAL),
            };
        }
        self.install_node(Node::Signal(crate::ipc::SignalFd::new(mask)), "anon_inode:[signalfd]", flags)
    }

    /// Queue a signal on a signalfd of this process that takes it; false
    /// if none does (it is then delivered the usual way).
    pub fn signalfd_post(&self, sig: usize, code: i32, pid: u32, status: i32) -> bool {
        for f in self.fds.iter().flatten() {
            if let Node::Signal(s) = &f.node {
                if s.borrow().mask & (1 << (sig - 1)) != 0 {
                    s.borrow_mut().post(sig as u32, code, pid, status);
                    return true;
                }
            }
        }
        false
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

    /// `change` a socket's state; epoll sets go on watching it.
    pub fn sock_change<T>(&mut self, fd: i64, change: impl FnOnce(&mut Sock) -> Result<T, i64>) -> Result<T, i64> {
        let before = self.ready_of(fd)?;
        let r = change(self.sock(fd)?)?;
        let after = self.ready_of(fd)?;
        for f in self.fds.iter().flatten() {
            if let Node::Epoll(e) = &f.node {
                e.borrow_mut().moved(fd, &before, &after);
            }
        }
        Ok(r)
    }

    /// `socket(AF_UNIX, type, 0)`; `ty` carries SOCK_NONBLOCK/SOCK_CLOEXEC.
    pub fn socket(&mut self, ty: u64) -> Result<i64, i64> {
        let stype = Self::sock_type(ty)?;
        self.install_node(Node::Sock(Sock::Fresh { stype, name: None }), "socket:", ty)
    }

    /// An internet socket (see [`Node::Inet`]).
    pub fn inet(&mut self, family: u64, ty: u64) -> Result<i64, i64> {
        let stype = (ty & 0xf) as u32;
        if !matches!(stype, 1..=3 | 5) {
            return Err(EINVAL);
        }
        if stype == crate::ipc::SOCK_STREAM && family != 40 {
            // TCP reaches this machine itself (loopback), over the same
            // queues as local sockets. The descriptor's path keeps the
            // family; see `tcp_family`.
            let path = if family == 10 { TCP6 } else { TCP4 };
            return self.install_node(Node::Sock(Sock::Fresh { stype, name: None }), path, ty);
        }
        if stype == crate::ipc::SOCK_DGRAM && matches!(family, 2 | 10) {
            return self.install_node(Node::Net(crate::inet::open(family as u16, false)), "socket:", ty);
        }
        self.install_node(Node::Inet(family as u32, stype), "socket:", ty)
    }

    /// The host's socket behind `fd`, if there can be one.
    pub fn net_of(&self, fd: i64) -> Option<crate::inet::Ref> {
        match &self.fd(fd).ok()?.node {
            Node::Net(n) => Some(n.clone()),
            _ => None,
        }
    }

    /// The TCP socket `fd` is about to connect to another machine: from now
    /// on it is one of the host's.
    pub fn tcp_out(&mut self, fd: i64) -> Result<(), i64> {
        let family = self.tcp_family(fd).ok_or(EINVAL)?;
        let port = match self.sock(fd)? {
            Sock::Fresh { name, .. } => name.as_deref().and_then(|n| n.strip_prefix("tcp:")?.parse().ok()),
            Sock::Connected { .. } => return Err(EISCONN),
            _ => return Err(EINVAL),
        };
        let before = self.ready_of(fd)?;
        let n = crate::inet::open(family, true);
        n.borrow_mut().set_port(port.unwrap_or(0));
        self.fd_mut(fd)?.node = Node::Net(n.clone());
        let after = Ready::Net(n);
        for f in self.fds.iter().flatten() {
            if let Node::Epoll(e) = &f.node {
                e.borrow_mut().moved(fd, &before, &after);
            }
        }
        Ok(())
    }

    /// May this user open internet sockets? Android's packages without the
    /// INTERNET permission may not: `netd` keeps a map of them for a BPF
    /// program (`inet_socket_create`), whose answer this is.
    pub fn may_internet(&self, uid: u32) -> bool {
        const INTERNET: u8 = 4;
        if uid % 100_000 < 10_000 {
            return true;
        }
        let pins = self.bpf_pins.borrow();
        let Some(crate::bpf::Obj::Map(m)) = pins.get("/sys/fs/bpf/netd_shared/map_netd_uid_permission_map") else { return true };
        let v = m.borrow().lookup(&uid.to_le_bytes());
        v.map_or(true, |v| v[0] & INTERNET != 0) // (not listed: it may)
    }

    /// The address family of the TCP socket `fd`, if it is one. Its names
    /// are "tcp:<port>", whichever family it is: an IPv6 listener also takes
    /// IPv4 connections.
    pub fn tcp_family(&self, fd: i64) -> Option<u16> {
        match self.fd(fd).ok()?.path.as_str() {
            TCP4 => Some(2),
            TCP6 => Some(10),
            _ => None,
        }
    }

    /// A TCP port nothing listens on, for a socket that didn't choose one.
    pub fn free_port(&self) -> Result<u16, i64> {
        thread_local!(static NEXT: Cell<u16> = const { Cell::new(0) });
        for _ in 0..28232 {
            let n = NEXT.get();
            NEXT.set((n + 1) % 28232);
            let port = 32768 + n;
            if !self.sockets.borrow().get(&format!("tcp:{port}")).is_some_and(|w| w.strong_count() > 0) {
                return Ok(port);
            }
        }
        Err(EADDRINUSE)
    }

    /// Give the TCP socket `fd` a port if it has none (before `listen` and
    /// `connect`).
    pub fn tcp_autobind(&mut self, fd: i64) -> Result<(), i64> {
        if matches!(self.sock(fd)?, Sock::Fresh { name: None, .. }) {
            let port = self.free_port()?;
            self.bind(fd, &format!("tcp:{port}"))?;
        }
        Ok(())
    }

    /// Connect vsock socket `fd` to the emulator's pipe service (host
    /// port 5000): from then on it is a goldfish pipe connection, opened
    /// by writing `pipe:<service>\0`.
    pub fn vsock_to_pipe(&mut self, fd: i64) -> Result<(), i64> {
        let gpu = self.gpu.clone();
        let f = self.fds.get_mut(fd as usize).and_then(Option::as_mut).ok_or(EBADF)?;
        if !matches!(f.node, Node::Inet(40, _)) {
            return Err(EINVAL);
        }
        f.node = Node::Gpu(crate::gpu::Conn::new(gpu));
        f.path = "socket:[vsock]".into();
        Ok(())
    }

    /// The (family, type) of the internet socket `fd`, if it is one.
    pub fn inet_of(&self, fd: i64) -> Option<(u32, u32)> {
        match self.fd(fd).ok()?.node {
            Node::Inet(f, t) => Some((f, t)),
            _ => None,
        }
    }

    /// A netlink socket (`AF_NETLINK`): one queue, of the kernel's answers.
    /// Its name keeps the protocol and its address.
    pub fn netlink(&mut self, ty: u64, protocol: u32, pid: u32) -> Result<i64, i64> {
        let port = self.net.borrow_mut().port(pid);
        let p = crate::ipc::Pipe::new(true);
        let name = Some(format!("netlink:{protocol}:{port}"));
        let s = Sock::Connected { stype: ty as u32 & 0xf, rx: Some(PipeEnd::new(&p, false)), tx: Some(PipeEnd::new(&p, true)), name, peer: None };
        self.install_node(Node::Sock(s), "socket:", ty)
    }

    /// The netlink socket `fd` joins and leaves multicast groups.
    pub fn netlink_groups(&self, fd: i64, add: u64, drop: u64) -> Result<(), i64> {
        let (protocol, port) = self.netlink_of(fd).ok_or(EINVAL)?;
        if let Node::Sock(Sock::Connected { tx: Some(tx), .. }) = &self.fd(fd)?.node {
            self.net.borrow_mut().listen(protocol, port, add, drop, || tx.clone());
        }
        Ok(())
    }

    /// The protocol and address of a netlink socket.
    pub fn netlink_of(&self, fd: i64) -> Option<(u32, u32)> {
        match &self.fd(fd).ok()?.node {
            Node::Sock(s) => Self::netlink_name(s),
            _ => None,
        }
    }

    fn netlink_name(s: &Sock) -> Option<(u32, u32)> {
        let Sock::Connected { name: Some(n), .. } = s else { return None };
        let (protocol, port) = n.strip_prefix("netlink:")?.split_once(':')?;
        Some((protocol.parse().ok()?, port.parse().ok()?))
    }

    pub fn socketpair(&mut self, ty: u64, by: crate::ipc::Peer) -> Result<(i64, i64), i64> {
        let stype = Self::sock_type(ty)?;
        let (a, b) = Sock::pair(stype, None, None);
        a.sent_by(by);
        b.sent_by(by);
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
        if !matches!(self.sock(fd)?, Sock::Fresh { name: None, .. }) {
            return Err(EINVAL);
        }
        if name.starts_with('/') {
            // Like Linux, a socket bound to a path is a file there (init
            // then sets its owner and mode).
            let host = self.host(name, false)?;
            self.changed(&self.walk(name, false)?, false);
            fs::File::create(&host).map_err(|e| io_errno(&e))?;
            self.socket_files.borrow_mut().insert(name.to_string(), None);
        }
        let reg = self.sockets.clone();
        let s = self.sock(fd)?;
        if s.stype() == crate::ipc::SOCK_DGRAM {
            let l = s.bind_dgram(&reg, name);
            self.socket_files.borrow_mut().insert(name.to_string(), Some(l));
        } else if let Sock::Fresh { name: n, .. } = s {
            *n = Some(name.to_string());
        }
        Ok(())
    }

    pub fn accept(&mut self, fd: i64, flags: u64) -> Result<(i64, Option<String>), i64> {
        let nb = self.fd(fd)?.flags & O_NONBLOCK != 0;
        let path = if self.tcp_family(fd).is_some() { self.fd(fd)?.path.clone() } else { "socket:".into() };
        let s = self.sock(fd)?.accept(nb)?;
        let peer = match &s {
            Sock::Connected { peer, .. } => peer.clone(),
            _ => None,
        };
        Ok((self.install_node(Node::Sock(s), &path, flags)?, peer))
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
    /// A generated directory (in /proc): its entries as (name, d_type).
    pub fn open_listing(&mut self, gpath: &str, names: Vec<(String, u8)>, flags: u64) -> Result<i64, i64> {
        let parent = normalize(gpath, "..");
        let mut v = vec![(ino(gpath), 4u8, ".".to_string()), (ino(&parent), 4, "..".to_string())];
        v.extend(names.into_iter().map(|(n, t)| (ino(&normalize(gpath, &n)), t, n)));
        let node = Node::Dir(Some(v), 0);
        self.install(Fd { node, path: gpath.into(), flags: 0, cloexec: flags & O_CLOEXEC != 0, via: None }, 0)
    }

    /// The open file descriptor numbers, in order.
    pub fn open_fds(&self) -> Vec<usize> {
        self.fds.iter().enumerate().filter(|(_, f)| f.is_some()).map(|(k, _)| k).collect()
    }

    /// A directory's stat (for generated directories).
    /// A generated (`/proc`) file's `stat`: no size, as on Linux.
    pub fn file_stat(gpath: &str) -> Stat {
        Stat { ino: ino(gpath), mode: S_IFREG | 0o444, ..Default::default() }
    }

    pub fn dir_stat(gpath: &str) -> Stat {
        Stat { ino: ino(gpath), mode: S_IFDIR | 0o555, size: 0, mtime: 0, rdev: 0, ..Default::default() }
    }

    pub fn open_bytes(&mut self, gpath: &str, data: &[u8], flags: u64) -> Result<i64, i64> {
        let s = Shm::new(0, "");
        s.borrow_mut().write_at(0, data);
        s.borrow_mut().seals = F_SEAL_SEAL | F_SEAL_WRITE | F_SEAL_GROW | F_SEAL_SHRINK;
        let node = Node::Shm(s, Rc::new(Cell::new(0)));
        self.install(Fd { node, path: gpath.into(), flags: 0, cloexec: flags & O_CLOEXEC != 0, via: None }, 0)
    }

    /// Open a kept, writable generated file (a process's `oom_score_adj`):
    /// every open shares `s`, each with its own offset.
    pub fn open_shared(&mut self, gpath: &str, s: ShmRef, flags: u64) -> Result<i64, i64> {
        let node = Node::Shm(s, Rc::new(Cell::new(0)));
        self.install(Fd { node, path: gpath.into(), flags: flags & O_ACCMODE, cloexec: flags & O_CLOEXEC != 0, via: None }, 0)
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
        self.install(Fd { node, path: format!("/memfd:{name} (deleted)"), flags: O_RDWR, cloexec: flags & MFD_CLOEXEC != 0, via: None }, 0)
    }

    /// A buffer from the DMA heap (media codecs work in these): for the
    /// guest, memory that programs share like a memfd's.
    pub fn dma_buf(&mut self, len: u64, flags: u64) -> Result<i64, i64> {
        if len == 0 || len > 1 << 30 {
            return Err(EINVAL);
        }
        let s = Shm::new(len.next_multiple_of(4096) as usize, "dmabuf");
        s.borrow_mut().seals = F_SEAL_SEAL | F_SEAL_SHRINK | F_SEAL_GROW;
        let node = Node::Shm(s, Rc::new(Cell::new(0)));
        self.install(Fd { node, path: DMA_BUF.into(), flags: O_RDWR, cloexec: flags & O_CLOEXEC != 0, via: None }, 0)
    }

    pub fn is_dma_buf(&self, fd: i64) -> bool {
        self.fd(fd).is_ok_and(|f| f.path == DMA_BUF)
    }

    pub fn is_heap(&self, fd: i64) -> bool {
        self.fd(fd).is_ok_and(|f| matches!(f.node, Node::Dev(Dev::Heap)))
    }

    pub fn net(&self) -> std::cell::RefMut<'_, crate::netlink::Net> {
        self.net.borrow_mut()
    }

    /// The tunnel device open as `fd`.
    pub fn tun(&self, fd: i64) -> Option<Rc<crate::netlink::Tun>> {
        match &self.fd(fd).ok()?.node {
            Node::Tun(t) => Some(t.clone()),
            _ => None,
        }
    }

    /// The shared memory behind `fd` (memfd or ashmem).
    pub fn shm(&self, fd: i64) -> Result<ShmRef, i64> {
        match &self.fd(fd)?.node {
            Node::Shm(s, _) => Ok(s.clone()),
            Node::Bpf(crate::bpf::Obj::Map(m)) => m.borrow().mapped().ok_or(EINVAL),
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

    /// Is `fd` the goldfish sync device or a fence?
    pub fn is_sync(&self, fd: i64) -> bool {
        self.fd(fd).is_ok_and(|f| matches!(f.node, Node::Sync(_)))
    }

    /// When the fence `fd` signaled (guest monotonic ns), if it is one.
    pub fn fence_time(&self, fd: i64) -> Option<u64> {
        self.fd(fd).ok().and_then(|f| match f.node {
            Node::Sync(t) if t != 0 => Some(t),
            _ => None,
        })
    }

    /// A new fence, signaled at `signaled_ns` (guest CLOCK_MONOTONIC).
    pub fn fence(&mut self, signaled_ns: u64) -> Result<i64, i64> {
        self.install_node(Node::Sync(signaled_ns), "sync_file", O_CLOEXEC)
    }

    /// An open goldfish address space device.
    pub fn addr_space(&self, fd: i64) -> Result<crate::gpu::AddrSpaceRef, i64> {
        match &self.fd(fd)?.node {
            Node::AddrSpace(s) => Ok(s.clone()),
            _ => Err(ENOTTY),
        }
    }

    pub fn is_binder(&self, fd: i64) -> bool {
        self.fd(fd).is_ok_and(|f| matches!(f.node, Node::Binder(_)))
    }

    /// The page-cache object for the regular file open as `fd` (see
    /// `page_cache`), filled from the file when first mapped.
    pub fn file_pages(&self, fd: i64) -> Result<ShmRef, i64> {
        let f = self.fd(fd)?;
        if let Node::Image(o, _) = &f.node {
            return Ok(o.clone());
        }
        let Node::File(file) = &f.node else { return Err(ENODEV) };
        let host = self.host(&f.path, true)?;
        let md = file.metadata().map_err(|e| io_errno(&e))?;
        let stamp = (md.len(), md.modified().unwrap_or(UNIX_EPOCH));
        let mut cache = self.page_cache.borrow_mut();
        if let Some(obj) = cache.get(&host).filter(|e| (e.1, e.2) == stamp).and_then(|e| e.0.upgrade()) {
            return Ok(obj);
        }
        cache.retain(|_, e| e.0.strong_count() > 0);
        let _op = crate::hv::stats::file_op("load", &f.path);
        let mut data = Vec::new();
        {
            use std::io::{Read, Seek, SeekFrom};
            let mut file: &File = file;
            let here = file.stream_position().map_err(|e| io_errno(&e))?;
            file.seek(SeekFrom::Start(0)).map_err(|e| io_errno(&e))?;
            let r = file.read_to_end(&mut data);
            file.seek(SeekFrom::Start(here)).map_err(|e| io_errno(&e))?;
            r.map_err(|e| io_errno(&e))?;
        }
        let obj = crate::memory::Shm::new(data.len(), &f.path);
        obj.borrow_mut().write_at(0, &data);
        cache.insert(host, (Rc::downgrade(&obj), stamp.0, stamp.1));
        Ok(obj)
    }

    pub fn is_shm(&self, fd: i64) -> bool {
        self.fd(fd).is_ok_and(|f| match &f.node {
            Node::Bpf(crate::bpf::Obj::Map(m)) => m.borrow().mapped().is_some(),
            n => matches!(n, Node::Shm(..)),
        })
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
            Node::Net(n) => Ok(n.borrow().pending()),
            Node::File(h) => {
                let pos = h.stream_position().map_err(|e| io_errno(&e))?;
                let len = h.metadata().map_err(|e| io_errno(&e))?.len();
                Ok(len.saturating_sub(pos) as usize)
            }
            Node::Shm(s, pos) | Node::Image(s, pos) => Ok((s.borrow().len() as u64).saturating_sub(pos.get()) as usize),
            Node::Dev(_) | Node::Stdin => Ok(0),
            _ => Err(ENOTTY),
        }
    }

    /// Read a whole guest file (used to load the dynamic linker).
    pub fn read_file(&self, gpath: &str) -> Result<Vec<u8>, i64> {
        let real = self.walk(gpath, true)?;
        if let Some(data) = self.overlaid(&real) {
            return Ok(data.data.to_vec());
        }
        if read_only_fs(&real) {
            if let Some(o) = self.image(&real, &self.host_stat(&real)?)? {
                let mut b = vec![0; o.borrow().len()];
                o.borrow().read_at(0, &mut b);
                return Ok(b);
            }
        }
        fs::read(self.map(&real)?).map_err(|e| io_errno(&e))
    }
}

/// Whether `path` is on one of the image's read-only filesystems: the
/// partitions, and each APEX (mounted read-only under /apex).
pub fn read_only_fs(path: &str) -> bool {
    const RO: [&str; 8] = ["/system", "/system_ext", "/product", "/vendor", "/odm", "/vendor_dlkm", "/odm_dlkm", "/system_dlkm"];
    let under = |p: &str| path == p || path.strip_prefix(p).is_some_and(|r| r.starts_with('/'));
    RO.iter().any(|p| under(p)) || path.strip_prefix("/apex/").is_some_and(|r| r.contains('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nameless_file_can_get_a_name() {
        let dir = TempDir::new("tmpfile").unwrap();
        fs::create_dir(dir.0.join("d")).unwrap();
        let mut v = Vfs::new(Some(dir.0.clone()));
        let names = || fs::read_dir(dir.0.join("d")).unwrap().count();
        assert_eq!(v.open(AT_FDCWD, "/d", O_TMPFILE | O_DIRECTORY), Err(EINVAL), "must be written");
        let a = v.open(AT_FDCWD, "/d", O_TMPFILE | O_DIRECTORY | 1).unwrap();
        let b = v.open(AT_FDCWD, "/d", O_TMPFILE | O_DIRECTORY | O_RDWR).unwrap();
        assert!(matches!(v.write(a, b"hello"), Ok(WriteTo::Done(5))));
        let from = v.fd(a).unwrap().path.clone();
        v.link(&from, "/d/name", true).unwrap();
        let other = v.fd(b).unwrap().path.clone();
        assert_eq!(v.link(&other, "/d/name", true), Err(EEXIST));
        v.close(a).unwrap();
        v.close(b).unwrap();
        assert_eq!((names(), fs::read(dir.0.join("d/name")).unwrap()), (1, b"hello".to_vec()));
    }

    #[test]
    fn heap_buffers_have_a_fixed_size() {
        let root = TempDir::new("heap").unwrap();
        let mut v = Vfs::new(Some(root.0.clone()));
        let h = v.open(AT_FDCWD, "/dev/dma_heap/system", 0).unwrap();
        assert!(v.is_heap(h) && !v.is_dma_buf(h));
        let b = v.dma_buf(5000, O_CLOEXEC).unwrap();
        assert!(v.is_dma_buf(b) && !v.is_heap(b));
        assert_eq!(v.lseek(b, 0, 2), Ok(8192));
        assert!(v.ftruncate(b, 4096).is_err());
        assert_eq!(v.dma_buf(0, 0), Err(EINVAL));
    }

    #[test]
    fn unknown_flags_are_refused() {
        let mut v = Vfs::new(None);
        assert_eq!(v.eventfd(0, 0xffff_ffff), Err(EINVAL));
        assert_eq!(v.memfd("", 0xffff_ffff), Err(EINVAL));
        assert!(v.eventfd(0, 1 | O_NONBLOCK | O_CLOEXEC).is_ok() && v.memfd("a", 3).is_ok());
    }

    #[test]
    fn phones_sharing_a_root() {
        let root = TempDir::new("shared").unwrap();
        for d in ["system", "data"] {
            fs::create_dir(root.0.join(d)).unwrap();
        }
        fs::write(root.0.join("system/a"), "image").unwrap();
        fs::write(root.0.join("data/old"), "not theirs").unwrap();
        fs::write(root.0.join(SYMLINK_TABLE), "/etc -> /system\n/data/link -> /system\n").unwrap();
        fs::write(root.0.join(META_TABLE), "/system/a 1 2 600\n/data/old 5 5 -\n").unwrap();
        let dirs = [TempDir::new("one").unwrap(), TempDir::new("two").unwrap()];
        let phone = |k: usize| Vfs::with_own(Some(root.0.clone()), Some(dirs[k].0.clone()), Default::default());
        let one = phone(0);
        assert_eq!(one.read_file("/etc/a").unwrap(), b"image");
        assert_eq!(one.stat_path("/system/a").unwrap().uid, 1);
        assert!(one.stat_path("/data/old").is_err() && one.lstat_path("/data/link").is_err());
        one.mkdir("/data/app").unwrap();
        one.set_meta("/data/app", Some((7, 7)), None).unwrap();
        one.symlink("/data/app", "/data/link").unwrap();
        drop(one);
        let one = phone(0);
        assert_eq!(one.stat_path("/data/link").unwrap().uid, 7, "kept");
        assert_eq!(one.read_file("/etc/a").unwrap(), b"image");
        assert!(phone(1).stat_path("/data/app").is_err(), "the other has its own");
        assert!(!root.0.join("data/app").exists());
        assert!(!fs::read_to_string(root.0.join(SYMLINK_TABLE)).unwrap().contains("app"));
    }

    #[test]
    fn tcp_over_loopback() {
        let mut v = Vfs::new(Some(std::env::temp_dir()));
        let (l, c) = (v.inet(10, 1).unwrap(), v.inet(2, 1).unwrap());
        let reg = v.sockets.clone();
        assert_eq!(v.sock(c).unwrap().connect(&reg, "tcp:9", [5, 1000, 1001]), Err(ECONNREFUSED));
        v.tcp_autobind(l).unwrap();
        v.sock(l).unwrap().listen(&reg, [4, 0, 0]).unwrap();
        let name = v.sock(l).unwrap().name().unwrap();
        v.tcp_autobind(c).unwrap();
        v.sock(c).unwrap().connect(&reg, &name, [5, 1000, 1001]).unwrap();
        assert_eq!(v.sock(c).unwrap().peer_cred(), Some([4, 0, 0]));
        let (s, peer) = v.accept(l, 0).unwrap();
        assert_eq!(v.sock(s).unwrap().peer_cred(), Some([5, 1000, 1001]));
        assert_eq!((v.tcp_family(s), v.tcp_family(c)), (Some(10), Some(2)));
        assert!(peer.is_some() && peer == v.sock(c).unwrap().name() && peer.as_deref() != Some(&name));
        assert_eq!(v.sock(s).unwrap().write(b"@", false), Ok(1));
        let mut b = [0; 4];
        assert_eq!((v.sock(c).unwrap().read(&mut b, false), b[0]), (Ok(1), b'@'));
        // The port is taken while something listens on it.
        let other = v.inet(2, 1).unwrap();
        assert_eq!(v.bind(other, &name), Err(EADDRINUSE));
    }

    #[test]
    fn a_pseudo_terminal_joins_two_sides() {
        let dir = TempDir::new("pty").unwrap();
        let mut v = Vfs::new(Some(dir.0.clone()));
        let m = v.open(AT_FDCWD, "/dev/ptmx", 2).unwrap();
        assert_eq!(pty_of(&v.fd(m).unwrap().path), Some(0));
        assert_eq!(v.ready_of(m).unwrap().revents() & (crate::vfs::POLLIN | 0x10), 0, "nothing yet, and no hangup");
        let s = v.open(AT_FDCWD, "/dev/pts/0", 2).unwrap();
        assert_eq!(v.stat_path("/dev/pts/0").unwrap().rdev, 136 << 8);
        let _ = v.write(s, b"out").unwrap();
        let mut b = [0; 8];
        assert_eq!((v.read(m, &mut b), &b[..3]), (Ok(3), &b"out"[..]));
        let _ = v.write(m, b"in").unwrap();
        let s2 = v.open(AT_FDCWD, "/dev/pts/0", 2).unwrap();
        assert_eq!(v.read(s2, &mut b), Ok(2));
        v.close(s).unwrap();
        v.close(s2).unwrap();
        assert_ne!(v.ready_of(m).unwrap().revents() & 0x10, 0, "hung up");
        v.close(m).unwrap();
        assert_eq!(v.open(AT_FDCWD, "/dev/pts/0", 2), Err(ENOENT));
    }

    /// A fence remembers when it signaled, also through dup; 0 (the sync
    /// device's value) means none.
    #[test]
    fn fences_keep_their_signal_time() {
        let mut v = Vfs::new(None);
        let a = v.fence(1_234_567).unwrap();
        let b = v.fence(9_000_000_000).unwrap();
        assert!(v.is_sync(a) && v.is_sync(b));
        assert_eq!(v.fence_time(a), Some(1_234_567));
        assert_eq!(v.fence_time(b), Some(9_000_000_000));
        let d = v.dup(a, 0, None, false).unwrap();
        assert_eq!(v.fence_time(d), Some(1_234_567));
        assert_eq!(v.fence(0).map(|f| v.fence_time(f)), Ok(None));
    }

    /// A name once reported missing is found as soon as it exists, however
    /// it came to be, and missing again once it is gone.
    #[test]
    fn missing_files_are_noticed_when_made() {
        let dir = TempDir::new("missing").unwrap();
        let mut v = Vfs::new(Some(dir.0.clone()));
        let gone = |v: &mut Vfs, p: &str| {
            for _ in 0..2 {
                assert_eq!(v.stat_path(p).map(|s| s.size), Err(ENOENT), "{p}");
                assert_eq!(v.open(AT_FDCWD, p, 0), Err(ENOENT), "{p}");
            }
        };
        let there = |v: &mut Vfs, p: &str| {
            assert!(v.stat_path(p).is_ok(), "{p}");
            let fd = v.open(AT_FDCWD, p, 0).unwrap_or_else(|e| panic!("{p}: {e}"));
            v.close(fd).unwrap();
        };
        for p in ["/d", "/d/a", "/d/b", "/d/c", "/e", "/e/a", "/l"] {
            gone(&mut v, p);
        }
        v.mkdir("/d").unwrap();
        there(&mut v, "/d");
        gone(&mut v, "/d/a");
        let fd = v.open(AT_FDCWD, "/d/a", 1 | O_CREAT).unwrap();
        v.close(fd).unwrap();
        there(&mut v, "/d/a");
        v.link("/d/a", "/d/c", false).unwrap();
        there(&mut v, "/d/c");
        v.rename("/d/a", "/d/b").unwrap();
        there(&mut v, "/d/b");
        gone(&mut v, "/d/a");
        v.rename("/d", "/e").unwrap();
        there(&mut v, "/e/b");
        gone(&mut v, "/d/b");
        gone(&mut v, "/d");
        gone(&mut v, "/l/b");
        v.symlink("/e", "/l").unwrap();
        there(&mut v, "/l/b");
        v.unlink("/l", false).unwrap();
        gone(&mut v, "/l/b");
        v.unlink("/e/b", false).unwrap();
        gone(&mut v, "/e/b");
        // A socket's name and a pinned BPF object are files too.
        gone(&mut v, "/e/s");
        let s = v.socket(1).unwrap();
        v.bind(s, "/e/s").unwrap();
        assert!(v.stat_path("/e/s").is_ok());
        for d in ["/sys", "/sys/fs", "/sys/fs/bpf"] {
            if v.stat_path(d).is_err() {
                v.mkdir(d).unwrap();
            }
        }
        gone(&mut v, "/sys/fs/bpf/m");
        let map = crate::bpf::Obj::Map(Rc::new(RefCell::new(crate::bpf::Map::new(1, 4, 8, 2, 0, [0; 16]).unwrap())));
        let b = v.bpf_fd(map, false).unwrap();
        v.bpf_pin(b, "/sys/fs/bpf/m").unwrap();
        assert!(v.stat_path("/sys/fs/bpf/m").is_ok());
    }

    /// HyperFluid's own files replace the image's or join them, wherever
    /// one looks; the pack keeps the image's.
    #[test]
    fn own_files_over_the_image() {
        let dir = TempDir::new("overlay").unwrap();
        let etc = dir.0.join("vendor/etc");
        fs::create_dir_all(etc.join("permissions")).unwrap();
        fs::write(etc.join("display_settings.xml"), "image").unwrap();
        fs::write(etc.join("other.xml"), "other").unwrap();
        let (settings, feature) = (crate::desktop::FILES[0], crate::desktop::FILES[1]);
        let list = |v: &mut Vfs, p: &str| {
            let fd = v.open(AT_FDCWD, p, O_DIRECTORY).unwrap();
            let b = v.getdents(fd, 4096).unwrap();
            v.close(fd).unwrap();
            let (mut at, mut names) = (0, Vec::new());
            while at < b.len() {
                let n = u16::from_le_bytes([b[at + 16], b[at + 17]]) as usize;
                let name = &b[at + 19..at + n];
                names.push(String::from_utf8(name[..name.iter().position(|c| *c == 0).unwrap()].to_vec()).unwrap());
                at += n;
            }
            names
        };
        {
            let mut v = Vfs::new(Some(dir.0.clone()));
            v.overlay = crate::desktop::files(true);
            v.symlink("/vendor", "/v").unwrap();
            for (p, text) in crate::desktop::FILES {
                let st = v.stat_path(p).unwrap();
                assert_eq!((st.size, st.mode), (text.len() as u64, S_IFREG | 0o444), "{p}");
                assert_eq!(v.read_file(p).unwrap(), text.as_bytes());
                let mut child = v.fork().unwrap();
                let fd = child.open(AT_FDCWD, &p.replace("/vendor", "/v"), 0).unwrap();
                let mut b = vec![0; 4096];
                let n = child.read(fd, &mut b).unwrap();
                assert_eq!(&b[..n], text.as_bytes());
                assert_eq!(child.fstat(fd).unwrap().ino, st.ino);
                assert_eq!(v.open(AT_FDCWD, p, 1), Err(EROFS));
                assert_eq!(v.open(AT_FDCWD, p, O_DIRECTORY), Err(ENOTDIR));
            }
            assert_eq!(list(&mut v, "/vendor/etc"), [".", "..", "display_settings.xml", "other.xml", "permissions"]);
            assert_eq!(list(&mut v, "/vendor/etc/permissions"), [".", "..", feature.0.rsplit('/').next().unwrap()]);
            assert_eq!(v.read_file("/vendor/etc/other.xml").unwrap(), b"other");
            assert!(v.ro_stats.borrow().keys().all(|k| k != settings.0 && k != feature.0));
        }
        // Without them (phone mode, same root): the image's.
        let mut v = Vfs::new(Some(dir.0.clone()));
        v.overlay = &[];
        assert_eq!(v.read_file(settings.0).unwrap(), b"image");
        assert_eq!(v.stat_path(settings.0).unwrap().size, 5);
        assert_eq!(v.stat_path(feature.0).err(), Some(ENOENT));
        assert_eq!(list(&mut v, "/vendor/etc/permissions"), [".", ".."]);
        drop(v);
        if let Ok(pack) = fs::read(dir.0.join(crate::pack::NAME)) {
            assert!(!pack.windows(8).any(|w| w == b"freeform"));
        }
    }

    #[test]
    fn a_listing_answers_for_a_read_only_directory() {
        let dir = TempDir::new("listing").unwrap();
        fs::create_dir_all(dir.0.join("system/lib/sub")).unwrap();
        fs::write(dir.0.join("system/lib/a.so"), b"abc").unwrap();
        fs::write(dir.0.join("system/lib/").join(host_name("x:y").as_ref()), b"").unwrap();
        for mode in [CacheMode::On, CacheMode::Check, CacheMode::Off] {
            let mut v = Vfs::new(Some(dir.0.clone()));
            v.mode = mode;
            let st = v.stat_path("/system/lib/a.so").unwrap();
            assert_eq!(st, Vfs::stat_host("/system/lib/a.so", &dir.0.join("system/lib/a.so")).map(|s| v.with_meta("/system/lib/a.so", s)).unwrap());
            assert!(v.stat_path("/system/lib/sub").unwrap().is_dir());
            assert!(v.stat_path("/system/lib/x:y").is_ok());
            assert_eq!(v.stat_path("/system/lib/b.so"), Err(ENOENT));
            assert_eq!(v.stat_path("/system/none/b.so"), Err(ENOENT));
            assert_eq!(v.stat_path("/system/lib/A.so").is_ok(), cfg!(windows), "the host's rule for case stays");
            assert_eq!(v.stale.get(), 0);
            assert_eq!(v.ro_dirs.borrow().contains_key("/system/lib"), mode != CacheMode::Off);
        }
        // A name made there by the guest is noticed.
        let v = Vfs::new(Some(dir.0.clone()));
        assert_eq!(v.host_link("/system/lib/new"), Ok(None));
        assert_eq!(v.listed("/system/lib/new"), Listed::Absent);
        v.mkdir("/system/lib/new").unwrap();
        assert!(v.stat_path("/system/lib/new").unwrap().is_dir());
    }

    /// A file's cached `stat` never outlives a change to it, whoever made
    /// it: through a descriptor opened before, copied, or whose file was
    /// since renamed, or by another of its names.
    #[test]
    fn cached_stats_follow_writes() {
        let dir = TempDir::new("stats").unwrap();
        let mut v = Vfs::new(Some(dir.0.clone()));
        v.mode = CacheMode::On;
        let size = |v: &Vfs, p: &str| v.stat_path(p).unwrap().size;
        let fd = v.open(AT_FDCWD, "/a", O_RDWR | O_CREAT).unwrap();
        assert_eq!(size(&v, "/a"), 0);
        assert!(v.write(fd, b"four").is_ok());
        assert_eq!(size(&v, "/a"), 4);
        v.rename("/a", "/b").unwrap();
        assert_eq!(size(&v, "/b"), 4);
        v.pwrite(fd, b"eight", 3).unwrap();
        assert_eq!(size(&v, "/b"), 8);
        let mut child = v.fork().unwrap();
        v.close(fd).unwrap();
        assert_eq!(size(&v, "/b"), 8);
        assert!(!v.stats.borrow().contains_key("/b"), "the child can still write");
        child.ftruncate(fd, 2).unwrap();
        assert_eq!(size(&v, "/b"), 2);
        drop(child);
        assert!(v.writers.borrow().is_empty());
        assert_eq!(size(&v, "/b"), 2);
        assert!(v.stats.borrow().contains_key("/b"), "nobody can: kept");
        // Opening to write forgets it; so does a second name.
        let fd = v.open(AT_FDCWD, "/b", 1 | O_TRUNC).unwrap();
        assert_eq!(size(&v, "/b"), 0);
        v.close(fd).unwrap();
        assert_eq!(size(&v, "/b"), 0);
        v.link("/b", "/c", false).unwrap();
        assert_eq!((size(&v, "/b"), size(&v, "/c")), (0, 0));
        let fd = v.open(AT_FDCWD, "/c", 1).unwrap();
        assert!(v.write(fd, b"xyz").is_ok());
        v.close(fd).unwrap();
        assert_eq!((size(&v, "/b"), size(&v, "/c")), (3, 3));
        // Both names of tracefs are the same files.
        let (t, d) = ("/sys/kernel/tracing/instances/x", "/sys/kernel/debug/tracing/instances/x");
        assert!(v.stat_path(t).is_err() && v.stat_path(d).is_err());
        v.mkdir(d).unwrap();
        assert!(v.stat_path(t).is_ok() && v.stat_path(d).is_ok());
        assert_eq!(v.mkdir("/sys/kernel/debug/tracing"), Err(EEXIST));
    }

    /// Many random operations, each cached answer checked against
    /// the host (as `HF_VFS_CACHE=check` does).
    #[test]
    fn caches_agree_with_the_host() {
        let dir = TempDir::new("agree").unwrap();
        let mut v = Vfs::new(Some(dir.0.clone()));
        v.mode = CacheMode::Check;
        let mut seed = 0x1234_5678_9abc_def1u64;
        let mut rnd = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 20) as usize % n
        };
        let mut paths: Vec<String> = Vec::new();
        for top in ["", "/dev", "/dev/cpuctl"] {
            for a in ["a", "b", "c"] {
                paths.push(format!("{top}/{a}"));
                paths.extend(["a", "b", "cpu.shares"].map(|b| format!("{top}/{a}/{b}")));
            }
        }
        v.mkdir("/dev/cpuctl").unwrap();
        let mut open: Vec<i64> = Vec::new();
        for _ in 0..1500 {
            let (p, q) = (paths[rnd(paths.len())].clone(), paths[rnd(paths.len())].clone());
            match rnd(14) {
                0 | 1 => drop(v.mkdir(&p)),
                2 => drop(v.unlink(&p, false)),
                3 => drop(v.unlink(&p, true)),
                4 => drop(v.rename(&p, &q)),
                5 => drop(v.link(&p, &q, false)),
                6 => drop(v.symlink(&q, &p)),
                7..=9 => {
                    let flags = [0, 1, O_RDWR | O_CREAT, 1 | O_CREAT | O_TRUNC, O_CREAT, O_DIRECTORY][rnd(6)];
                    open.extend(v.open(AT_FDCWD, &p, flags));
                }
                10 if !open.is_empty() => drop(v.write(open[rnd(open.len())], b"data").map(|_| ())),
                11 if !open.is_empty() => drop(v.ftruncate(open[rnd(open.len())], 3)),
                12 | 13 if !open.is_empty() => v.close(open.swap_remove(rnd(open.len()))).unwrap(),
                _ => {}
            }
            for _ in 0..3 {
                let p = &paths[rnd(paths.len())];
                let _ = (v.stat_path(p), v.lstat_path(p), v.readlink(p));
            }
        }
        assert_eq!(v.stale.get(), 0);
        assert!(!v.stats.borrow().is_empty());
    }

    /// Owners and modes are there in the next run, also when this one is
    /// killed (its table never written out whole).
    #[test]
    fn shared_storage_keeps_its_name() {
        let d = TempDir::new("fuse").unwrap();
        for p in ["data/media/0/Pictures", "mnt/user/0/emulated", "storage"] {
            fs::create_dir_all(d.0.join(p)).unwrap();
        }
        let mut v = Vfs::new(Some(d.0.clone()));
        let c = v.open(AT_FDCWD, crate::fuse::PATH, 2).unwrap();
        assert_eq!(v.mount_fuse("/mnt/appfuse/1_2", &format!("fd={c}")), Err(ENODEV));
        v.mount_fuse("/mnt/user/0/emulated", &format!("fd={c},rootmode=40000")).unwrap();
        v.bind_mount("/mnt/user/0", "/storage").unwrap();
        let f = v.open(AT_FDCWD, "/storage/emulated/0/Pictures/a", 1 | O_CREAT).unwrap();
        assert_eq!(v.fd(f).unwrap().shown(), "/storage/emulated/0/Pictures/a");
        assert!(d.0.join("data/media/0/Pictures/a").exists());
        assert_eq!(["/storage/emulated/0/Pictures", "/data/media/0/Pictures", "/storage"].map(|p| v.shared(p)), [true, false, false]);
        // By a directory's descriptor, and by the hidden name.
        let dir = v.open(AT_FDCWD, "/storage/emulated/0", O_DIRECTORY).unwrap();
        let g = v.open(dir, "Pictures/a", 0).unwrap();
        // Who watches the folder hears of changes in it, by either name.
        let w = v.inotify(O_NONBLOCK).unwrap();
        assert_eq!(v.watch(w, "/storage/emulated/0/Pictures", 0xfff), Ok(1));
        v.close(f).unwrap();
        v.mkdir("/data/media/0/Pictures/d").unwrap();
        v.unlink("/storage/emulated/0/Pictures/d", true).unwrap();
        let mut b = [0; 200];
        assert_eq!(v.read(w, &mut b), Ok(96));
        assert_eq!((b[4], b[37], b[69], v.read(w, &mut b)), (8, 1, 2, Err(EAGAIN)));
        assert_eq!(v.fd(g).unwrap().shown(), "/storage/emulated/0/Pictures/a");
        let h = v.open(AT_FDCWD, "/data/media/0/Pictures/a", 0).unwrap();
        assert_eq!(v.fd(h).unwrap().shown(), "/data/media/0/Pictures/a");
        assert!(v.umount_fuse("/mnt/user/0/emulated"));
        assert_eq!(v.stat_path("/storage/emulated/0/Pictures/a").err(), Some(ENOENT));
        assert_eq!(v.read(c, &mut [0; 100]), Err(ENODEV));
    }

    #[test]
    fn owners_are_kept() {
        let dir = TempDir::new("meta").unwrap();
        let start = || Vfs::new(Some(dir.0.clone()));
        let get = |v: &Vfs, p: &str| v.stat_path(p).map(|s| (s.uid, s.gid, s.mode & 0o7777)).unwrap();
        let v = start();
        for d in ["/d", "/d/e", "/x"] {
            v.mkdir(d).unwrap();
        }
        v.set_meta("/d/e", Some((1000, 1001)), None).unwrap();
        v.set_meta("/d/e", None, Some(0o700)).unwrap();
        v.set_meta("/x", Some((5, 5)), Some(0o711)).unwrap();
        v.rename("/d", "/f").unwrap();
        v.unlink("/x", true).unwrap();
        v.mkdir("/x").unwrap();
        let check = |v: &Vfs| {
            assert_eq!(get(v, "/f/e"), (1000, 1001, 0o700));
            assert_eq!(get(v, "/x"), (0, 0, 0o755));
        };
        check(&v);
        check(&start()); // `v` hasn't written its table out yet
        let lines = || fs::read_to_string(dir.0.join(META_TABLE)).unwrap().lines().filter(|l| !l.is_empty()).count();
        let n = lines();
        v.set_meta("/f/e", None, Some(0o700)).unwrap();
        assert_eq!(lines(), n, "no change, nothing written");
        drop(v);
        assert_eq!(lines(), 1);
        check(&start());
    }

    /// tracefs is there (the atrace HAL aborts without its event root),
    /// tracing is off, control writes read back, and trace_marker drops
    /// what is written to it.
    #[test]
    fn tracefs_is_mounted() {
        let dir = TempDir::new("tracefs-test").unwrap();
        let mut v = Vfs::new(Some(dir.0.clone()));
        for root in ["/sys/kernel/tracing", "/sys/kernel/debug/tracing"] {
            for d in ["", "/events", "/events/sched/sched_switch", "/options", "/instances"] {
                assert!(v.stat_path(&format!("{root}{d}")).unwrap().is_dir(), "{root}{d}");
            }
            assert_eq!(v.read_file(&format!("{root}/tracing_on")).unwrap(), b"0\n");
            let m = v.open(AT_FDCWD, &format!("{root}/trace_marker"), 1).unwrap();
            assert!(v.write(m, b"B|1|x").is_ok());
            v.close(m).unwrap();
        }
        let fd = v.open(AT_FDCWD, "/sys/kernel/tracing/events/sched/sched_switch/enable", 1 | O_TRUNC).unwrap();
        assert!(v.write(fd, b"1").is_ok());
        v.close(fd).unwrap();
        assert_eq!(v.read_file("/sys/kernel/debug/tracing/events/sched/sched_switch/enable").unwrap(), b"1");
        v.mkdir("/sys/kernel/tracing/instances/wifi").unwrap();
        assert!(v.stat_path("/sys/kernel/debug/tracing/instances/wifi").unwrap().is_dir());
    }
}
