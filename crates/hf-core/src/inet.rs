//! The internet, through the host's own sockets.
//!
//! There is no packet path: a connection an app makes is a connection of
//! the host. The guest sees one wired interface, `eth1` (see
//! [`crate::netlink`]), with the address [`GUEST`]; [`DNS`] stands for the
//! host's own name server. Only IPv4 goes out, and nothing comes in that
//! wasn't asked for: ports the guest listens on are reachable from inside
//! it alone.
//!
//! The host's sockets never block. All of them signal one event when
//! something happens; [`poll`] then tells the waiting threads.

use crate::waits::{changed, key_of};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

pub const GUEST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
pub const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
pub const DNS: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);

const EAGAIN: i64 = 11;
const EINVAL: i64 = 22;
const EPIPE: i64 = 32;
const EDESTADDRREQ: i64 = 89;
const EMSGSIZE: i64 = 90;
const EADDRINUSE: i64 = 98;
const ENETUNREACH: i64 = 101;
const ECONNRESET: i64 = 104;
const EISCONN: i64 = 106;
const ENOTCONN: i64 = 107;
const ECONNREFUSED: i64 = 111;
const EALREADY: i64 = 114;
pub const EINPROGRESS: i64 = 115;

const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;
const POLLERR: i16 = 8;
const POLLHUP: i16 = 0x10;
const POLLRDHUP: i16 = 0x2000;

/// Datagrams kept for a socket that doesn't read them.
const QUEUE: usize = 256;

pub type Ref = Rc<RefCell<Net>>;

#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
    Fresh,
    Connecting,
    Connected,
    /// Connecting failed.
    Failed,
}

/// A TCP connection out of the guest, or a UDP socket.
pub struct Net {
    /// AF_INET or AF_INET6 (which reaches IPv4 as `::ffff:a.b.c.d`).
    pub family: u16,
    stream: bool,
    host: Option<sys::Socket>,
    state: State,
    /// The guest's port (0: none yet).
    port: u16,
    /// Who it is connected to, as the guest knows it.
    peer: Option<SocketAddrV4>,
    /// The host's name server, when that is who it talks to.
    dns: Option<SocketAddrV4>,
    /// The error SO_ERROR reports, once.
    error: i64,
    /// Datagrams from the guest itself.
    inbox: VecDeque<(SocketAddrV4, Vec<u8>)>,
    /// A receive waits this long (SO_RCVTIMEO; ns, 0: for ever).
    pub patience: u64,
    /// A blocking `connect` is going on.
    pub waiting: bool,
    /// Waiting for an answer since then.
    asked: Option<Instant>,
    /// Shut down for: reading, writing.
    shut: [bool; 2],
    pub gen: u64,
}

thread_local! {
    static OPEN: RefCell<Vec<Weak<RefCell<Net>>>> = const { RefCell::new(Vec::new()) };
    /// UDP ports in use.
    static PORTS: RefCell<HashMap<u16, Weak<RefCell<Net>>>> = RefCell::default();
    static NEXT: Cell<u16> = const { Cell::new(0) };
    static SERVER: Cell<Option<(Instant, Option<Ipv4Addr>)>> = const { Cell::new(None) };
}

/// Is there a network at all (`HF_NET=0`: no)?
pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| cfg!(windows) && std::env::var("HF_NET").map_or(true, |v| v != "0"))
}

/// Is this address the guest itself?
pub fn local(a: Ipv4Addr) -> bool {
    a.is_loopback() || a.is_unspecified() || a == GUEST
}

/// The host's address for one the guest names; the name server's is
/// looked up now and then, as the host may change networks.
pub(crate) fn outside(to: SocketAddrV4) -> Result<SocketAddrV4, i64> {
    let a = *to.ip();
    if !on() {
        return Err(ENETUNREACH);
    }
    if a == DNS {
        if to.port() != 53 {
            return Err(ECONNREFUSED);
        }
        let known = SERVER.get().filter(|s| s.0.elapsed() < Duration::from_secs(10));
        let (_, server) = known.unwrap_or_else(|| {
            let s = (Instant::now(), sys::name_server());
            SERVER.set(Some(s));
            s
        });
        return server.map(|s| SocketAddrV4::new(s, 53)).ok_or(ENETUNREACH);
    }
    // The way for files between the PC and HyperFluid's home app.
    #[cfg(windows)]
    if a == GATEWAY && to.port() == crate::linuxvm::share::PORT {
        return crate::linuxvm::share::address().ok_or(ECONNREFUSED);
    }
    // (The rest of the guest's own little network: there is nobody. Nor is
    // there a way to services only the host itself is meant to reach.)
    if a.octets()[..3] == GUEST.octets()[..3] || a.is_loopback() || a.is_unspecified() {
        return Err(ECONNREFUSED);
    }
    Ok(to)
}

pub fn open(family: u16, stream: bool) -> Ref {
    let n = Net { family, stream, host: None, state: State::Fresh, port: 0, peer: None, dns: None, error: 0, inbox: VecDeque::new(), patience: 0, waiting: false, asked: None, shut: [false; 2], gen: 0 };
    let n = Rc::new(RefCell::new(n));
    OPEN.with_borrow_mut(|o| {
        o.retain(|w| w.strong_count() > 0);
        o.push(Rc::downgrade(&n));
    });
    n
}

/// A free port.
fn ephemeral() -> u16 {
    PORTS.with_borrow(|p| loop {
        NEXT.set((NEXT.get() + 1) % 28232);
        let port = 32768 + NEXT.get();
        if p.get(&port).is_none_or(|w| w.strong_count() == 0) {
            return port;
        }
    })
}

/// Give a UDP socket its port (0: any free one).
pub fn bind(n: &Ref, port: u16) -> Result<(), i64> {
    if n.borrow().port != 0 {
        return Err(EINVAL);
    }
    let taken = PORTS.with_borrow(|p| p.get(&port).is_some_and(|w| w.strong_count() > 0));
    // (mDNS and the like share theirs: the last one gets what arrives.)
    if port != 0 && taken && !matches!(port, 1900 | 5353) {
        return Err(EADDRINUSE);
    }
    let port = if port == 0 { ephemeral() } else { port };
    n.borrow_mut().port = port;
    PORTS.with_borrow_mut(|p| {
        p.retain(|_, w| w.strong_count() > 0);
        p.insert(port, Rc::downgrade(n));
    });
    Ok(())
}

/// Send a datagram: to `to`, or to whom it is connected.
pub fn send_to(n: &Ref, data: &[u8], to: Option<SocketAddrV4>) -> Result<usize, i64> {
    let to = to.or(n.borrow().peer).ok_or(EDESTADDRREQ)?;
    if data.len() > 65507 {
        return Err(EMSGSIZE);
    }
    if n.borrow().port == 0 {
        bind(n, 0)?;
    }
    if to.ip().is_multicast() || to.ip().is_broadcast() || (to.ip().octets()[..3] == GUEST.octets()[..3] && to.ip().octets()[3] == 255) {
        return if on() { Ok(data.len()) } else { Err(ENETUNREACH) }; // nobody hears it
    }
    if local(*to.ip()) {
        let from = SocketAddrV4::new(if *to.ip() == GUEST { GUEST } else { Ipv4Addr::LOCALHOST }, n.borrow().port);
        let Some(there) = PORTS.with_borrow(|p| p.get(&to.port()).and_then(Weak::upgrade)) else { return Ok(data.len()) };
        let mut t = there.borrow_mut();
        // (A connected socket hears only its peer.)
        if t.peer.is_none_or(|p| p.port() == from.port() && local(*p.ip())) && t.inbox.len() < QUEUE {
            t.inbox.push_back((from, data.to_vec()));
            t.touch();
        }
        return Ok(data.len());
    }
    n.borrow_mut().send_out(data, outside(to)?, *to.ip() == DNS)
}

/// Send on a connected socket.
pub fn send(n: &Ref, data: &[u8]) -> Result<usize, i64> {
    if n.borrow().stream {
        return n.borrow_mut().send(data);
    }
    send_to(n, data, None)
}

/// Did anything happen on the host's sockets? Tell who waits for it.
pub fn poll() {
    if !sys::signaled() {
        return;
    }
    let all: Vec<Ref> = OPEN.with_borrow(|o| o.iter().filter_map(Weak::upgrade).collect());
    for n in all {
        let mut n = n.borrow_mut();
        let Some((events, failed)) = n.host.as_ref().map(sys::Socket::events) else { continue };
        if events == 0 {
            continue;
        }
        if n.state == State::Connecting && events & sys::CONNECT != 0 {
            n.state = if failed == 0 { State::Connected } else { State::Failed };
            n.error = failed;
        }
        if events & !sys::WRITE != 0 {
            n.asked = None;
        }
        n.touch();
    }
}

/// Has something happened that [`poll`] hasn't told yet?
pub fn news() -> bool {
    let news = sys::signaled();
    if news {
        sys::happened();
    }
    news
}

/// Is an answer on its way? (Not one that takes longer than 5 seconds.)
/// The guest's clock must not run ahead then.
pub fn expecting() -> bool {
    OPEN.with_borrow(|o| o.iter().filter_map(Weak::upgrade).any(|n| n.borrow().asked.is_some_and(|t| t.elapsed() < Duration::from_secs(5))))
}

pub use sys::{event, happened};

impl Net {
    fn touch(&mut self) {
        self.gen += 1;
        changed(key_of(self));
    }

    pub fn is_stream(&self) -> bool {
        self.stream
    }

    fn host(&mut self) -> Result<&sys::Socket, i64> {
        if self.host.is_none() {
            self.host = Some(sys::Socket::new(self.stream)?);
        }
        Ok(self.host.as_ref().unwrap())
    }

    /// Start connecting (TCP), or choose the peer (UDP; `None`: no longer
    /// any). TCP says EINPROGRESS until [`Net::revents`] has POLLOUT.
    pub fn connect(&mut self, to: Option<SocketAddrV4>) -> Result<(), i64> {
        match self.state {
            State::Connecting => return Err(EALREADY),
            State::Connected if self.stream => return Err(EISCONN),
            State::Failed => {
                (self.state, self.host) = (State::Fresh, None);
                if self.error != 0 {
                    return Err(std::mem::take(&mut self.error));
                }
            }
            _ => {}
        }
        let Some(to) = to else {
            (self.peer, self.state) = (None, State::Fresh);
            return Ok(());
        };
        if self.port == 0 {
            self.port = ephemeral(); // (UDP: `bind` came first)
        }
        if !self.stream {
            if !local(*to.ip()) && !to.ip().is_multicast() {
                outside(to)?;
            }
            (self.peer, self.state) = (Some(to), State::Connected);
            return Ok(());
        }
        let real = outside(to)?;
        self.dns = (*to.ip() == DNS).then_some(real);
        self.host()?.connect(real)?;
        (self.peer, self.state, self.asked) = (Some(to), State::Connecting, Some(Instant::now()));
        Err(EINPROGRESS)
    }

    /// For a `connect` that waited: how it ended, if it has.
    pub fn connected(&mut self) -> Option<Result<(), i64>> {
        match self.state {
            State::Connecting => None,
            State::Failed => {
                let e = if self.error == 0 { ECONNREFUSED } else { self.error };
                (self.state, self.host, self.error) = (State::Fresh, None, 0);
                Some(Err(e))
            }
            _ => Some(Ok(())),
        }
    }

    fn send_out(&mut self, data: &[u8], real: SocketAddrV4, dns: bool) -> Result<usize, i64> {
        if dns {
            self.dns = Some(real);
        }
        let n = self.host()?.send_to(data, real)?;
        self.asked = Some(Instant::now());
        Ok(n)
    }

    /// TCP: send what fits.
    pub fn send(&mut self, data: &[u8]) -> Result<usize, i64> {
        match self.state {
            State::Connected if self.shut[1] => return Err(EPIPE),
            State::Connected => {}
            State::Connecting => return Err(EAGAIN),
            State::Failed if self.error != 0 => return Err(std::mem::take(&mut self.error)),
            _ => return Err(EPIPE),
        }
        let n = self.host()?.send(&data[..data.len().min(1 << 18)])?;
        self.asked = Some(Instant::now());
        Ok(n)
    }

    /// Receive: (size of the datagram, or bytes got; who sent it).
    pub fn recv(&mut self, buf: &mut [u8], peek: bool) -> Result<(usize, Option<SocketAddrV4>), i64> {
        if self.stream {
            return match self.state {
                State::Connecting => Err(EAGAIN),
                State::Failed if self.error != 0 => Err(std::mem::take(&mut self.error)),
                State::Failed => Ok((0, None)),
                State::Fresh => Err(ENOTCONN),
                State::Connected if self.shut[0] || buf.is_empty() => Ok((0, None)),
                State::Connected => Ok((self.host()?.recv(buf, peek)?, None)),
            };
        }
        let mut take = |d: &[u8]| {
            let n = d.len().min(buf.len());
            buf[..n].copy_from_slice(&d[..n]);
            d.len()
        };
        if let Some((from, d)) = self.inbox.front() {
            let got = (take(d), Some(*from));
            if !peek {
                self.inbox.pop_front();
            }
            return Ok(got);
        }
        if self.shut[0] {
            return Ok((0, None));
        }
        let Some(host) = &self.host else { return Err(EAGAIN) };
        let mut d = vec![0; 65536];
        loop {
            let (n, mut from) = match host.recv_from(&mut d, peek) {
                // An earlier datagram was refused: Linux tells only
                // connected sockets.
                Err(ECONNRESET) if self.peer.is_some() => return Err(ECONNREFUSED),
                Err(ECONNRESET) => continue,
                r => r?,
            };
            if self.dns == Some(from) {
                from = SocketAddrV4::new(DNS, 53);
            }
            if self.peer.is_some_and(|p| p != from) {
                // Not from its peer: not for this socket.
                if peek {
                    let _ = host.recv_from(&mut d, false);
                }
                continue;
            }
            self.asked = None;
            return Ok((take(&d[..n]), Some(from)));
        }
    }

    /// `FIONREAD`.
    pub fn pending(&self) -> usize {
        self.inbox.front().map(|d| d.1.len()).unwrap_or_else(|| self.host.as_ref().map_or(0, sys::Socket::pending))
    }

    /// `how`: 0 reading, 1 writing, 2 both.
    pub fn shutdown(&mut self, how: u64) -> Result<(), i64> {
        if how > 2 {
            return Err(EINVAL);
        }
        if self.state != State::Connected {
            return Err(ENOTCONN);
        }
        self.shut[0] |= how != 1;
        self.shut[1] |= how != 0;
        if let Some(h) = self.host.as_ref().filter(|_| self.stream) {
            h.shutdown(how as i32);
        }
        self.touch();
        Ok(())
    }

    pub fn take_error(&mut self) -> i64 {
        std::mem::take(&mut self.error)
    }

    pub fn name(&self) -> SocketAddrV4 {
        let ip = match self.peer {
            Some(p) if p.ip().is_loopback() => Ipv4Addr::LOCALHOST,
            Some(_) => GUEST,
            None => Ipv4Addr::UNSPECIFIED,
        };
        SocketAddrV4::new(ip, self.port)
    }

    pub fn peer(&self) -> Result<SocketAddrV4, i64> {
        self.peer.filter(|_| self.state == State::Connected).ok_or(ENOTCONN)
    }

    /// The port a TCP socket was bound to before it connected.
    pub fn set_port(&mut self, port: u16) {
        self.port = port;
    }

    pub fn revents(&self) -> i16 {
        let shut = if self.shut[0] { POLLIN | POLLRDHUP } else { 0 };
        if !self.stream {
            let here = if self.inbox.is_empty() { 0 } else { POLLIN };
            return shut | here | POLLOUT | self.host.as_ref().map_or(0, |h| h.ready() & POLLIN);
        }
        match (self.state, &self.host) {
            (State::Connecting, _) => 0,
            (State::Connected, Some(h)) => {
                let r = h.ready();
                // (The host says "hung up" as soon as the other side is done
                // sending; to Linux that is the end of what there is to read.)
                let ended = r & (POLLHUP | POLLERR) != 0;
                shut | r & (POLLIN | POLLOUT) | if ended { POLLIN | POLLOUT | POLLRDHUP } else { 0 } | if self.shut[1] && ended { POLLHUP } else { 0 }
            }
            (State::Failed, _) => POLLIN | POLLOUT | POLLHUP | POLLRDHUP | if self.error != 0 { POLLERR } else { 0 },
            _ => POLLOUT | POLLHUP,
        }
    }
}

/// An address a program gave: `None` for "no longer any" (AF_UNSPEC).
/// Of IPv6 there are only loopback and IPv4's addresses in it.
pub fn parse(b: &[u8]) -> Result<Option<SocketAddrV4>, i64> {
    let port = u16::from_be_bytes([*b.get(2).ok_or(EINVAL)?, *b.get(3).ok_or(EINVAL)?]);
    let ip = match (u16::from_le_bytes([b[0], b[1]]), b.len()) {
        (0, _) => return Ok(None),
        (2, 16..) => <[u8; 4]>::try_from(&b[4..8]).unwrap().into(),
        (10, 24..) => {
            let a = &b[8..24];
            match a[..12] {
                [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff] => <[u8; 4]>::try_from(&a[12..]).unwrap().into(),
                _ if a[..15] == [0; 15] && a[15] == 0 => Ipv4Addr::UNSPECIFIED,
                _ if a[..15] == [0; 15] && a[15] == 1 => Ipv4Addr::LOCALHOST,
                _ if a[0] == 0xff => Ipv4Addr::BROADCAST,
                _ => return Err(ENETUNREACH),
            }
        }
        (2 | 10, _) => return Err(EINVAL),
        _ => return Err(97), // EAFNOSUPPORT
    };
    Ok(Some(SocketAddrV4::new(ip, port)))
}

/// `struct sockaddr_in` or `sockaddr_in6`.
pub fn sockaddr(family: u16, a: SocketAddrV4) -> Vec<u8> {
    let mut b = [family.to_le_bytes(), a.port().to_be_bytes()].concat();
    if family == 10 {
        b.extend([0; 4]);
        match *a.ip() {
            Ipv4Addr::UNSPECIFIED => b.extend([0; 16]),
            ip => b.extend(ip.to_ipv6_mapped().octets()),
        }
        b.extend([0; 4]);
    } else {
        b.extend(a.ip().octets());
        b.extend([0; 8]);
    }
    b
}

/// Android's settings for `eth1`, as its Ethernet service keeps them: a
/// fixed address, so that nothing has to be asked for.
pub fn ipconfig() -> Vec<u8> {
    let mut b = 3u32.to_be_bytes().to_vec();
    let text = |b: &mut Vec<u8>, s: &str| {
        b.extend((s.len() as u16).to_be_bytes());
        b.extend(s.as_bytes());
    };
    for s in ["ipAssignment", "STATIC", "linkAddress", &GUEST.to_string()] {
        text(&mut b, s);
    }
    b.extend(24u32.to_be_bytes());
    text(&mut b, "gateway");
    b.extend(0u32.to_be_bytes()); // no destination: the default route
    b.extend(1u32.to_be_bytes()); // and there is a gateway:
    for s in [&GATEWAY.to_string(), "dns", &DNS.to_string(), "proxySettings", "NONE", "id", "eth1", "eos"] {
        text(&mut b, s);
    }
    b
}

/// Leave those settings in a new device's data folder (Android moves them
/// from there to where it keeps them now).
pub fn prepare(root: &std::path::Path, own: &std::path::Path) {
    let dir = own.join("data/misc/ethernet");
    if on() && root.join("system").is_dir() && !dir.join("ipconfig.txt").exists() {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("ipconfig.txt"), ipconfig());
    }
}

#[cfg(not(windows))]
pub(crate) mod sys {
    //! No network on other hosts yet.
    use std::net::{Ipv4Addr, SocketAddrV4};
    pub const READ: i32 = 1;
    pub const CONNECT: i32 = 16;
    pub const WRITE: i32 = 2;
    pub const CLOSE: i32 = 32;
    #[derive(Clone, Copy)]
    pub struct Bell;
    impl Bell {
        pub fn new() -> Bell {
            Bell
        }
        pub fn ring(self) {}
        pub fn wait(self, most: std::time::Duration) -> bool {
            std::thread::sleep(most.min(std::time::Duration::from_millis(5)));
            false
        }
    }
    pub enum Socket {}
    impl Socket {
        pub fn new(_: bool) -> Result<Socket, i64> {
            Err(super::ENETUNREACH)
        }
        pub fn events(&self) -> (i32, i64) {
            match *self {}
        }
        pub fn connect(&self, _: SocketAddrV4) -> Result<(), i64> {
            match *self {}
        }
        pub fn send(&self, _: &[u8]) -> Result<usize, i64> {
            match *self {}
        }
        pub fn send_to(&self, _: &[u8], _: SocketAddrV4) -> Result<usize, i64> {
            match *self {}
        }
        pub fn recv(&self, _: &mut [u8], _: bool) -> Result<usize, i64> {
            match *self {}
        }
        pub fn recv_from(&self, _: &mut [u8], _: bool) -> Result<(usize, SocketAddrV4), i64> {
            match *self {}
        }
        pub fn pending(&self) -> usize {
            match *self {}
        }
        pub fn shutdown(&self, _: i32) {}
        pub fn ready(&self) -> i16 {
            match *self {}
        }
    }
    pub fn signaled() -> bool {
        false
    }
    pub fn event() -> Option<*mut std::ffi::c_void> {
        None
    }
    pub fn happened() {}
    pub fn name_server() -> Option<Ipv4Addr> {
        None
    }
}

#[cfg(windows)]
pub(crate) mod sys {
    //! Windows' sockets.
    use std::cell::Cell;
    use std::ffi::c_void;
    use std::net::{Ipv4Addr, SocketAddrV4};

    pub const READ: i32 = 1;
    pub const WRITE: i32 = 2;
    pub const CONNECT: i32 = 16;
    pub const CLOSE: i32 = 32;
    const FIONREAD: i32 = 0x4004_667f;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Addr {
        family: u16,
        port: [u8; 2],
        ip: [u8; 4],
        zero: [u8; 8],
    }

    #[repr(C)]
    #[derive(Default)]
    struct Events {
        which: i32,
        errors: [i32; 10],
    }

    #[repr(C)]
    struct PollFd {
        socket: usize,
        events: i16,
        revents: i16,
    }

    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAStartup(version: u16, data: *mut u8) -> i32;
        fn WSAGetLastError() -> i32;
        fn WSASocketW(family: i32, ty: i32, protocol: i32, info: *const c_void, group: u32, flags: u32) -> usize;
        fn WSAEventSelect(s: usize, event: *mut c_void, which: i32) -> i32;
        fn WSAEnumNetworkEvents(s: usize, event: *mut c_void, out: *mut Events) -> i32;
        fn WSAPoll(fds: *mut PollFd, n: u32, ms: i32) -> i32;
        fn connect(s: usize, a: *const Addr, len: i32) -> i32;
        fn send(s: usize, b: *const u8, len: i32, flags: i32) -> i32;
        fn recv(s: usize, b: *mut u8, len: i32, flags: i32) -> i32;
        fn sendto(s: usize, b: *const u8, len: i32, flags: i32, a: *const Addr, alen: i32) -> i32;
        fn recvfrom(s: usize, b: *mut u8, len: i32, flags: i32, a: *mut Addr, alen: *mut i32) -> i32;
        fn shutdown(s: usize, how: i32) -> i32;
        fn closesocket(s: usize) -> i32;
        fn ioctlsocket(s: usize, cmd: i32, arg: *mut u32) -> i32;
        fn setsockopt(s: usize, level: i32, name: i32, v: *const i32, len: i32) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateEventW(security: *const c_void, manual: i32, initial: i32, name: *const u16) -> *mut c_void;
        fn SetEvent(h: *mut c_void) -> i32;
        fn WaitForSingleObject(h: *mut c_void, ms: u32) -> u32;
        fn WaitForMultipleObjects(n: u32, h: *const *mut c_void, all: i32, ms: u32) -> u32;
    }
    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetNetworkParams(out: *mut u8, len: *mut u32) -> u32;
    }

    thread_local!(static EVENT: Cell<*mut c_void> = const { Cell::new(std::ptr::null_mut()) });

    fn make_event() {
        if event().is_none() {
            EVENT.set(unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) });
        }
    }

    /// Wakes a thread that waits for its sockets.
    #[derive(Clone, Copy)]
    pub struct Bell(usize);

    impl Bell {
        /// (It is there for good.)
        pub fn new() -> Bell {
            Bell(unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) } as usize)
        }

        pub fn ring(self) {
            unsafe { SetEvent(self.0 as *mut c_void) };
        }

        /// Wait for the bell or this thread's sockets. True: something
        /// happened on those.
        pub fn wait(self, most: std::time::Duration) -> bool {
            make_event();
            let all = [EVENT.get(), self.0 as *mut c_void];
            unsafe { WaitForMultipleObjects(2, all.as_ptr(), 0, most.as_millis() as u32) == 0 }
        }
    }

    /// What this thread's sockets signal, once there is one.
    pub fn event() -> Option<*mut c_void> {
        Some(EVENT.get()).filter(|e| !e.is_null())
    }

    /// Something has: a wait that saw the event took it away.
    pub fn happened() {
        if let Some(e) = event() {
            unsafe { SetEvent(e) };
        }
    }

    /// Has something happened since the last call?
    pub fn signaled() -> bool {
        event().is_some_and(|e| unsafe { WaitForSingleObject(e, 0) } == 0)
    }

    /// The host's first IPv4 name server.
    pub fn name_server() -> Option<Ipv4Addr> {
        let mut len = 0u32;
        unsafe { GetNetworkParams(std::ptr::null_mut(), &mut len) };
        // (FIXED_INFO is aligned like a pointer.)
        let mut b = vec![0u64; (len as usize).div_ceil(8).max(100)];
        let mut size = b.len() as u32 * 8;
        if unsafe { GetNetworkParams(b.as_mut_ptr().cast(), &mut size) } != 0 {
            return None;
        }
        // HostName[132], DomainName[132], CurrentDnsServer*, DnsServerList
        // {Next*, IpAddress[16], ..}
        let mut at = unsafe { b.as_ptr().cast::<u8>().add(272) };
        loop {
            let text = unsafe { std::slice::from_raw_parts(at.add(8), 16) };
            let text = std::str::from_utf8(text.split(|&c| c == 0).next()?).ok()?;
            if let Some(ip) = text.parse::<Ipv4Addr>().ok().filter(|ip| !ip.is_unspecified()) {
                return Some(ip);
            }
            at = unsafe { *at.cast::<*const u8>() };
            if at.is_null() {
                return None;
            }
        }
    }

    /// The last error, as Linux numbers it.
    fn errno(e: i32) -> i64 {
        match e {
            10035 => 11, // WSAEWOULDBLOCK
            10013 => 13,
            10022 => 22,
            10024 => 24,
            10038 => 88,
            10040 => 90,
            10047 => 97,
            10048 => 98,
            10049 => 99,
            10050 => 100,
            10051 => 101,
            10053 => 103,
            10054 | 10052 => 104,
            10055 => 105,
            10056 => 106,
            10057 => 107,
            10058 => 32, // WSAESHUTDOWN
            10060 => 110,
            10061 => 111,
            10064 | 10065 => 113,
            _ => 5,
        }
    }

    fn check(r: i32) -> Result<usize, i64> {
        if r >= 0 { Ok(r as usize) } else { Err(errno(unsafe { WSAGetLastError() })) }
    }

    fn addr(a: SocketAddrV4) -> Addr {
        Addr { family: 2, port: a.port().to_be_bytes(), ip: a.ip().octets(), ..Default::default() }
    }

    pub struct Socket(usize);

    impl Socket {
        /// TCP or UDP over IPv4; never blocks.
        pub fn new(stream: bool) -> Result<Socket, i64> {
            static START: std::sync::Once = std::sync::Once::new();
            START.call_once(|| unsafe {
                WSAStartup(0x202, [0u64; 64].as_mut_ptr().cast());
            });
            make_event();
            let (ty, protocol) = if stream { (1, 6) } else { (2, 17) };
            // WSA_FLAG_OVERLAPPED, WSA_FLAG_NO_HANDLE_INHERIT
            let s = unsafe { WSASocketW(2, ty, protocol, std::ptr::null(), 0, 0x81) };
            if s == usize::MAX {
                return Err(errno(unsafe { WSAGetLastError() }));
            }
            let s = Socket(s);
            if stream {
                // (TCP_NODELAY: whether the guest wants to wait and gather
                // small writes makes no difference it could see.)
                unsafe { setsockopt(s.0, 6, 1, &1, 4) };
            }
            // (This also makes it non-blocking.)
            check(unsafe { WSAEventSelect(s.0, EVENT.get(), READ | WRITE | CONNECT | CLOSE) })?;
            Ok(s)
        }

        /// What happened since the last call, and why connecting failed.
        pub fn events(&self) -> (i32, i64) {
            let mut e = Events::default();
            unsafe { WSAEnumNetworkEvents(self.0, std::ptr::null_mut(), &mut e) };
            (e.which, if e.errors[4] == 0 { 0 } else { errno(e.errors[4]) })
        }

        pub fn connect(&self, to: SocketAddrV4) -> Result<(), i64> {
            match check(unsafe { connect(self.0, &addr(to), 16) }) {
                Ok(_) | Err(11) => Ok(()),
                Err(e) => Err(e),
            }
        }

        pub fn send(&self, b: &[u8]) -> Result<usize, i64> {
            check(unsafe { send(self.0, b.as_ptr(), b.len() as i32, 0) })
        }

        pub fn send_to(&self, b: &[u8], to: SocketAddrV4) -> Result<usize, i64> {
            check(unsafe { sendto(self.0, b.as_ptr(), b.len() as i32, 0, &addr(to), 16) })
        }

        pub fn recv(&self, b: &mut [u8], peek: bool) -> Result<usize, i64> {
            check(unsafe { recv(self.0, b.as_mut_ptr(), b.len().min(1 << 24) as i32, if peek { 2 } else { 0 }) })
        }

        pub fn recv_from(&self, b: &mut [u8], peek: bool) -> Result<(usize, SocketAddrV4), i64> {
            let (mut a, mut len) = (Addr::default(), 16);
            let n = check(unsafe { recvfrom(self.0, b.as_mut_ptr(), b.len() as i32, if peek { 2 } else { 0 }, &mut a, &mut len) })?;
            Ok((n, SocketAddrV4::new(a.ip.into(), u16::from_be_bytes(a.port))))
        }

        pub fn pending(&self) -> usize {
            let mut n = 0;
            unsafe { ioctlsocket(self.0, FIONREAD, &mut n) };
            n as usize
        }

        pub fn shutdown(&self, how: i32) {
            unsafe { shutdown(self.0, how) };
        }

        /// `poll` events now, as Linux numbers them.
        pub fn ready(&self) -> i16 {
            // POLLRDNORM 0x100, POLLWRNORM 0x10; POLLERR 1, POLLHUP 2.
            let mut p = PollFd { socket: self.0, events: 0x110, revents: 0 };
            if unsafe { WSAPoll(&mut p, 1, 0) } <= 0 {
                return 0;
            }
            [(0x100, super::POLLIN), (0x10, super::POLLOUT), (1, super::POLLERR), (2, super::POLLHUP)].iter().filter(|b| p.revents & b.0 != 0).fold(0, |a, b| a | b.1)
        }
    }

    impl Drop for Socket {
        fn drop(&mut self) {
            unsafe { closesocket(self.0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        let a = SocketAddrV4::new(Ipv4Addr::new(8, 9, 10, 11), 443);
        for f in [2, 10] {
            assert_eq!(parse(&sockaddr(f, a)), Ok(Some(a)));
        }
        assert_eq!(parse(&[0; 16]), Ok(None));
        let mut six = sockaddr(10, a);
        six[8] = 0x20;
        assert_eq!(parse(&six), Err(ENETUNREACH), "no IPv6");
        assert_eq!(outside(SocketAddrV4::new(GATEWAY, 80)), Err(if on() { ECONNREFUSED } else { ENETUNREACH }));
    }

    #[test]
    fn datagrams_inside() {
        let (a, b) = (open(2, false), open(10, false));
        bind(&b, 5000).unwrap();
        assert_eq!(bind(&open(2, false), 5000), Err(EADDRINUSE));
        let gen = b.borrow().gen;
        let to = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5000);
        assert_eq!(send_to(&a, b"hello", Some(to)), Ok(5));
        assert!(b.borrow().revents() & POLLIN != 0 && b.borrow().gen != gen);
        let mut buf = [0; 3];
        let (n, from) = b.borrow_mut().recv(&mut buf, false).unwrap();
        assert_eq!((n, &buf, from.unwrap().port()), (5, b"hel", a.borrow().name().port()));
        assert_eq!(b.borrow_mut().recv(&mut buf, false), Err(EAGAIN));
    }

    /// A connection of the host, against a server in this test.
    #[cfg(windows)]
    #[test]
    fn a_connection_out() {
        use std::io::{Read, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let std::net::SocketAddr::V4(at) = server.local_addr().unwrap() else { panic!() };
        let echo = std::thread::spawn(move || {
            let (mut s, _) = server.accept().unwrap();
            let mut b = [0; 4];
            s.read_exact(&mut b).unwrap();
            s.write_all(&b).unwrap();
        });
        let wait = |n: &Ref, want: i16| {
            for _ in 0..500 {
                poll();
                if n.borrow().revents() & want == want {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("no {want:#x}: {:#x}", n.borrow().revents());
        };
        // (`connect` itself refuses the host's own address.)
        let start = |n: &Ref, at| {
            let mut n = n.borrow_mut();
            n.host().unwrap().connect(at).unwrap();
            (n.state, n.peer) = (State::Connecting, Some(at));
        };
        let n = open(2, true);
        start(&n, at);
        wait(&n, POLLOUT);
        assert_eq!(n.borrow_mut().connected(), Some(Ok(())));
        assert_eq!(n.borrow_mut().send(b"ping"), Ok(4));
        assert!(expecting());
        wait(&n, POLLIN);
        let mut b = [0; 16];
        assert_eq!(n.borrow_mut().recv(&mut b, true).unwrap().0, 4);
        assert_eq!(n.borrow_mut().recv(&mut b, false).unwrap().0, 4);
        assert_eq!(&b[..4], b"ping");
        echo.join().unwrap();
        wait(&n, POLLIN | POLLRDHUP);
        assert_eq!(n.borrow_mut().recv(&mut b, false).unwrap().0, 0, "the end");
        // Nobody listens there any more.
        let n = open(2, true);
        start(&n, at);
        wait(&n, POLLOUT | POLLERR);
        assert_eq!(n.borrow_mut().take_error(), ECONNREFUSED);
    }
}
