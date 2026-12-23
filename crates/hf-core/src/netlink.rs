//! Netlink sockets: what the kernel answers to requests about the network.
//!
//! There are loopback, the idle `dummy0` of every Linux, and tunnels made
//! with `/dev/tun`. Addresses, routes and the routing rules are
//! kept as userspace wrote them (Android's `netd` installs its policy at
//! boot, reads it back and removes it), and never applied: there is no
//! packet path. `eth1` is the way out: connections go through the host's
//! sockets while it is up (see [`crate::inet`]). Changes are announced to
//! the multicast groups. Families other than NETLINK_ROUTE have nothing to
//! list, and accept what they are told.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

const EEXIST: i32 = 17;
const ENOENT: i32 = 2;
const ESRCH: i32 = 3;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
const EOPNOTSUPP: i32 = 95;
const ENETUNREACH: i32 = 101;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const F_REQUEST: u16 = 1;
const F_MULTI: u16 = 2;
const F_ACK: u16 = 4;
const F_CAPPED: u16 = 0x100;
const F_DUMP: u16 = 0x300;
const F_REPLACE: u16 = 0x100;
const F_EXCL: u16 = 0x200;
const F_CREATE: u16 = 0x400;
const F_APPEND: u16 = 0x800;

pub const ROUTE: u32 = 0;
const GENERIC: u32 = 16;

const NEWLINK: u16 = 16;
const DELLINK: u16 = 17;
const GETLINK: u16 = 18;
const SETLINK: u16 = 19;
const NEWADDR: u16 = 20;
const DELADDR: u16 = 21;
const GETADDR: u16 = 22;
const NEWROUTE: u16 = 24;
const DELROUTE: u16 = 25;
const GETROUTE: u16 = 26;
const NEWRULE: u16 = 32;
const DELRULE: u16 = 33;
const GETRULE: u16 = 34;

const AF_INET: u8 = 2;
const AF_INET6: u8 = 10;
/// Loopback's interface index.
const LO: u32 = 1;

const ARPHRD_ETHER: u16 = 1;
const ARPHRD_LOOPBACK: u16 = 772;
const ARPHRD_NONE: u16 = 0xfffe;

/// Size of a datagram of a dump, about.
const CHUNK: usize = 8192;

/// A message's fixed part and its attributes.
#[derive(Clone, PartialEq)]
struct Entry {
    head: [u8; 12],
    attrs: Vec<(u16, Vec<u8>)>,
}

impl Entry {
    /// `size`: of the family's fixed part (8 or 12 bytes).
    fn parse(b: &[u8], size: usize) -> Option<Entry> {
        let mut head = [0; 12];
        head[..size].copy_from_slice(b.get(..size)?);
        let (mut attrs, mut b) = (Vec::new(), &b[size..]);
        while b.len() >= 4 {
            let len = u16::from_le_bytes([b[0], b[1]]) as usize;
            if len < 4 || len > b.len() {
                return None;
            }
            // (The top two bits say how to read the value.)
            attrs.push((u16::from_le_bytes([b[2], b[3]]) & 0x3fff, b[4..len].to_vec()));
            b = &b[len.next_multiple_of(4).min(b.len())..];
        }
        Some(Entry { head, attrs })
    }

    fn new(head: [u8; 12], attrs: &[(u16, &[u8])]) -> Entry {
        Entry { head, attrs: attrs.iter().map(|(t, v)| (*t, v.to_vec())).collect() }
    }

    fn bytes(&self, size: usize) -> Vec<u8> {
        let mut b = self.head[..size].to_vec();
        for (t, v) in &self.attrs {
            b.extend((v.len() as u16 + 4).to_le_bytes());
            b.extend(t.to_le_bytes());
            b.extend(v);
            b.resize(b.len().next_multiple_of(4), 0);
        }
        b
    }

    fn get(&self, t: u16) -> Option<&[u8]> {
        self.attrs.iter().find(|a| a.0 == t).map(|a| &a.1[..])
    }

    fn u32(&self, t: u16) -> Option<u32> {
        Some(u32::from_le_bytes(self.get(t)?.get(..4)?.try_into().unwrap()))
    }

    fn family(&self) -> u8 {
        self.head[0]
    }

    /// The routing table: attribute 15 of both rules and routes, or the
    /// fixed part's byte.
    fn table(&self) -> u32 {
        self.u32(15).unwrap_or(self.head[4] as u32)
    }

    /// Is this what a request to delete `want` means? Everything it says
    /// has to be so; what it leaves out doesn't matter.
    fn matches(&self, want: &Entry, bytes: &[usize]) -> bool {
        self.family() == want.family()
            && (want.table() == 0 || want.table() == self.table())
            && bytes.iter().all(|&i| want.head[i] == 0 || want.head[i] == self.head[i])
            && want.attrs.iter().all(|(t, v)| *t == 15 || self.get(*t) == Some(v))
    }
}

/// The network as netlink shows it, one for the whole system.
pub struct Net {
    pub links: Vec<Link>,
    last_link: u32,
    /// In order of priority.
    rules: Vec<Entry>,
    routes: Vec<Entry>,
    addrs: Vec<Entry>,
    ports: u32,
    /// Sockets in multicast groups: protocol, address, groups (bit 0:
    /// group 1), and where they read from.
    listeners: Vec<(u32, u32, u64, crate::ipc::PipeEnd)>,
}

/// `eth1`'s index and hardware address. (Google's emulator images keep `eth0`
/// for their modem, closed to apps.)
const ETH1: u32 = 3;
const MAC: [u8; 6] = [2, 0, 0, 0x48, 0x46, 1];
pub const MAC_TEXT: &str = "02:00:00:48:46:01";

impl Default for Net {
    fn default() -> Self {
        // struct fib_rule_hdr: family, dst_len, src_len, tos, table, -, -,
        // action (1: look the table up), flags.
        let rule = |family, table: u8, prio: u32| Entry::new([family, 0, 0, 0, table, 0, 0, 1, 0, 0, 0, 0], &[(15, &(table as u32).to_le_bytes()), (6, &prio.to_le_bytes())]);
        // struct rtmsg: family, dst_len, src_len, tos, table, protocol
        // (2: the kernel's), scope (254: host), type (2: local), flags.
        let route = |family, len, dst: &[u8]| Entry::new([family, len, 0, 0, 255, 2, 254, 2, 0, 0, 0, 0], &[(15, &255u32.to_le_bytes()), (1, dst), (4, &LO.to_le_bytes())]);
        // struct ifaddrmsg: family, prefix length, flags (permanent), scope, index.
        let addr = |family, len, a: &[u8]| Entry::new([family, len, 0x80, 254, 1, 0, 0, 0, 0, 0, 0, 0], &[(1, a), (2, a)]);
        let mut one = [0; 16];
        one[15] = 1;
        let mut v4 = addr(AF_INET, 8, &[127, 0, 0, 1]);
        v4.attrs.push((3, b"lo\0".to_vec()));
        Net {
            links: vec![
                Link { index: LO, name: "lo".into(), kind: ARPHRD_LOOPBACK, flags: 8 | UP | RUNNING | LOWER_UP, mtu: 65536 },
                // (Broadcast, no ARP; down.)
                Link { index: 2, name: "dummy0".into(), kind: ARPHRD_ETHER, flags: 0x82, mtu: 1500 },
                // (Broadcast, multicast; down until Android wants it.)
                Link { index: ETH1, name: "eth1".into(), kind: ARPHRD_ETHER, flags: 0x1002, mtu: 1500 },
            ],
            last_link: ETH1,
            rules: vec![rule(AF_INET, 255, 0), rule(AF_INET6, 255, 0), rule(AF_INET, 254, 32766), rule(AF_INET6, 254, 32766), rule(AF_INET, 253, 32767)],
            routes: vec![route(AF_INET, 8, &[127, 0, 0, 0]), route(AF_INET, 32, &[127, 0, 0, 1]), route(AF_INET6, 128, &one)],
            addrs: vec![v4, addr(AF_INET6, 128, &one)],
            ports: 0,
            listeners: Vec::new(),
        }
    }
}

impl Net {
    pub fn link_named(&mut self, name: &str) -> Option<&mut Link> {
        self.links.iter_mut().find(|l| l.name == name)
    }

    fn has_link(&self, index: u32) -> bool {
        self.links.iter().any(|l| l.index == index)
    }

    /// Is the way out of the guest open?
    pub fn online(&self) -> bool {
        self.links.iter().any(|l| l.index == ETH1 && l.flags & UP != 0)
    }

    /// The first IPv4 address of a link, and its prefix length.
    pub fn address(&self, index: u32) -> Option<([u8; 4], u8)> {
        let a = self.addrs.iter().find(|a| a.family() == AF_INET && a.head[4..8] == index.to_le_bytes())?;
        Some((a.get(2).or(a.get(1))?.try_into().ok()?, a.head[1]))
    }

    /// The socket `port` of `protocol` joins the groups `add` and leaves
    /// `drop`; it reads what `to` writes.
    pub fn listen(&mut self, protocol: u32, port: u32, add: u64, drop: u64, to: impl FnOnce() -> crate::ipc::PipeEnd) {
        match self.listeners.iter_mut().find(|l| (l.0, l.1) == (protocol, port)) {
            Some(l) => l.2 = l.2 & !drop | add,
            None if add != 0 => self.listeners.push((protocol, port, add, to())),
            None => {}
        }
    }

    /// Tell a group of NETLINK_ROUTE.
    fn announce(&mut self, group: u32, ty: u16, body: &[u8]) {
        let mut b = (16 + body.len() as u32).to_le_bytes().to_vec();
        b.extend(ty.to_le_bytes());
        b.extend([0; 10]); // no flags, sequence number or sender
        b.extend(body);
        // (EPIPE: its reader is gone. A full one loses it.)
        self.listeners.retain(|l| l.0 != ROUTE || l.2 >> (group - 1) & 1 == 0 || l.3.write(&b, true) != Err(32));
    }

    /// Change a link's flags, and announce it.
    pub fn set_flags(&mut self, index: u32, flags: u32, mask: u32) {
        let Some(l) = self.links.iter_mut().find(|l| l.index == index) else { return };
        let before = l.flags;
        l.set_flags(flags, mask);
        let (now, bytes) = (l.flags, l.bytes());
        self.announce(1, NEWLINK, &bytes);
        if before & UP != 0 && now & UP == 0 {
            // Its routes go with it.
            let (gone, stay) = std::mem::take(&mut self.routes).into_iter().partition(|r| r.u32(4) == Some(index));
            self.routes = stay;
            for r in gone {
                self.announce(route_group(&r), DELROUTE, &r.bytes(12));
            }
        }
    }

    /// A new socket's address: the process id, as Linux gives the first.
    pub fn port(&mut self, pid: u32) -> u32 {
        self.ports += 1;
        if self.ports == 1 { pid } else { 0x8000_0000 | self.ports }
    }

    /// The kernel's answers, as datagrams, to what was sent on a socket of
    /// `protocol` with address `port`.
    pub fn request(&mut self, protocol: u32, port: u32, mut data: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while data.len() >= 16 {
            let len = u32::from_le_bytes(data[..4].try_into().unwrap()) as usize;
            if len < 16 || len > data.len() {
                break;
            }
            let (msg, rest) = (&data[..len], &data[len.next_multiple_of(4).min(data.len())..]);
            data = rest;
            let u16_at = |i: usize| u16::from_le_bytes([msg[i], msg[i + 1]]);
            let (ty, flags) = (u16_at(4), u16_at(6));
            let seq = &msg[8..12];
            let message = |ty: u16, flags: u16, body: &[u8]| {
                let mut b = (16 + body.len() as u32).to_le_bytes().to_vec();
                b.extend(ty.to_le_bytes());
                b.extend(flags.to_le_bytes());
                b.extend(seq);
                b.extend(port.to_le_bytes());
                b.extend(body);
                b.resize(b.len().next_multiple_of(4), 0);
                b
            };
            if flags & F_REQUEST == 0 {
                continue;
            }
            let dump = flags & F_DUMP == F_DUMP && (protocol != ROUTE || ty % 4 == 2);
            let res = match (protocol, ty) {
                (_, ..16) => Ok(Vec::new()), // control messages
                (ROUTE, _) => self.route(ty, flags, &msg[16..], dump),
                _ if dump => Ok(Vec::new()),
                // Generic netlink: there are no families to find.
                (GENERIC, 16) => Err(ENOENT),
                _ => Ok(Vec::new()),
            };
            match res {
                Ok(list) if dump => {
                    let mut b = Vec::new();
                    for (ty, body) in list {
                        b.extend(message(ty, F_MULTI, &body));
                        if b.len() >= CHUNK {
                            out.push(std::mem::take(&mut b));
                        }
                    }
                    if !b.is_empty() {
                        out.push(b);
                    }
                    out.push(message(NLMSG_DONE, F_MULTI, &[0; 4]));
                }
                Ok(list) => {
                    out.extend(list.iter().map(|(ty, body)| message(*ty, 0, body)));
                    if flags & F_ACK != 0 {
                        out.push(message(NLMSG_ERROR, F_CAPPED, &[&[0; 4], &msg[..16]].concat()));
                    }
                }
                Err(e) => out.push(message(NLMSG_ERROR, 0, &[&(-e).to_le_bytes(), msg].concat())),
            }
        }
        out
    }

    /// A NETLINK_ROUTE request: the messages it is answered with.
    fn route(&mut self, ty: u16, flags: u16, body: &[u8], dump: bool) -> Result<Vec<(u16, Vec<u8>)>, i32> {
        // A dump may ask with less than the whole fixed part (or, long
        // ago, with another one): only the family counts.
        let family = body.first().copied().unwrap_or(0);
        let list = |all: &[Entry], ty, size| Ok(all.iter().filter(|e| family == 0 || e.family() == family).map(|e| (ty, e.bytes(size))).collect());
        let entry = |size| Entry::parse(body, size).ok_or(EINVAL);
        match ty {
            GETLINK if dump => Ok(self.links.iter().map(|l| (NEWLINK, l.bytes())).collect()),
            GETLINK | SETLINK | NEWLINK | DELLINK => {
                // struct ifinfomsg: family, -, type, index, flags, change
                let index = u32::from_le_bytes(body.get(4..8).ok_or(EINVAL)?.try_into().unwrap());
                let e = Entry::parse(body.get(4..).ok_or(EINVAL)?, 12).ok_or(EINVAL)?;
                let named = e.get(3).or(e.get(53)).and_then(|n| std::str::from_utf8(n.split(|&b| b == 0).next()?).ok());
                let at = self.links.iter().position(|l| if index != 0 { l.index == index } else { named == Some(&l.name) });
                let Some(l) = at.map(|k| &mut self.links[k]) else {
                    // (No other kinds of interface can be made here.)
                    return Err(if ty == NEWLINK && flags & F_CREATE != 0 { EOPNOTSUPP } else { ENODEV });
                };
                match ty {
                    GETLINK => return Ok(vec![(NEWLINK, l.bytes())]),
                    DELLINK => return Err(EOPNOTSUPP),
                    NEWLINK if flags & F_EXCL != 0 => return Err(EEXIST),
                    _ => {}
                }
                let word = |i: usize| u32::from_le_bytes(e.head[i..i + 4].try_into().unwrap());
                l.mtu = e.u32(4).unwrap_or(l.mtu);
                let index = l.index;
                self.set_flags(index, word(4), word(8));
                Ok(Vec::new())
            }
            GETADDR => list(&self.addrs, NEWADDR, 8),
            NEWADDR | DELADDR => {
                let mut e = entry(8)?;
                if !self.has_link(u32::from_le_bytes(e.head[4..8].try_into().unwrap())) {
                    return Err(ENODEV);
                }
                if ty == NEWADDR && e.family() == AF_INET {
                    // As Linux shows it: with both the address and the
                    // other end's (or the same), and the link's name.
                    let ip = e.get(2).or(e.get(1)).ok_or(EINVAL)?.to_vec();
                    if ip == [0; 4] {
                        return Ok(Vec::new()); // Linux takes it, and does nothing
                    }
                    let index = u32::from_le_bytes(e.head[4..8].try_into().unwrap());
                    let far = e.get(1).unwrap_or(&ip).to_vec();
                    let label = self.links.iter().find(|l| l.index == index).map(|l| [l.name.as_bytes(), &[0]].concat());
                    let mut attrs = vec![(1, far), (2, ip)];
                    attrs.extend(e.get(4).filter(|b| *b != [0; 4]).map(|b| (4, b.to_vec())));
                    attrs.extend(label.map(|l| (3, l)));
                    attrs.extend(std::mem::take(&mut e.attrs).into_iter().filter(|a| a.0 > 4));
                    e.attrs = attrs;
                }
                let own = |e: &Entry| (e.head[4..8].to_vec(), e.get(2).or(e.get(1)).map(<[u8]>::to_vec));
                let at = self.addrs.iter().position(|o| o.family() == e.family() && o.head[1] == e.head[1] && own(o) == own(&e));
                match (ty, at) {
                    (NEWADDR, Some(_)) if flags & F_REPLACE == 0 => return Err(EEXIST),
                    (_, Some(k)) if ty == DELADDR => e = self.addrs.remove(k),
                    (NEWADDR, _) => {
                        // Permanent and usable at once, unless it says how
                        // long it lasts.
                        if e.get(6).is_none() {
                            e.head[2] |= 0x80;
                        }
                        if e.get(8).is_none() {
                            e.attrs.push((8, (e.head[2] as u32).to_le_bytes().to_vec()));
                        }
                        match at {
                            Some(k) => self.addrs[k] = e.clone(),
                            None => self.addrs.push(e.clone()),
                        }
                    }
                    _ => return Err(99), // EADDRNOTAVAIL
                }
                self.announce(if e.family() == AF_INET { 5 } else { 9 }, ty, &e.bytes(8));
                Ok(Vec::new())
            }
            GETRULE => list(&self.rules, NEWRULE, 12),
            NEWRULE => {
                let e = entry(12)?;
                if flags & F_EXCL != 0 && self.rules.contains(&e) {
                    return Err(EEXIST);
                }
                let prio = |e: &Entry| e.u32(6).unwrap_or(0);
                let at = self.rules.iter().position(|o| prio(o) > prio(&e)).unwrap_or(self.rules.len());
                self.rules.insert(at, e);
                Ok(Vec::new())
            }
            DELRULE => {
                let e = entry(12)?;
                let at = self.rules.iter().position(|o| o.matches(&e, &[1, 2, 3, 7])).ok_or(ENOENT)?;
                self.rules.remove(at);
                Ok(Vec::new())
            }
            GETROUTE if dump => list(&self.routes, NEWROUTE, 12),
            GETROUTE => {
                // The way to one address.
                let e = entry(12)?;
                let dst = e.get(1).unwrap_or(&[]);
                let to = self.routes.iter().filter(|r| r.family() == e.family() && r.table() == 255).find(|r| match r.family() {
                    AF_INET => dst.first() == Some(&127),
                    _ => r.get(1) == Some(dst),
                });
                // Or the default route of any table.
                let to = to.or_else(|| self.routes.iter().find(|r| r.family() == e.family() && r.head[1] == 0 && r.u32(4).is_some()));
                Ok(vec![(NEWROUTE, to.ok_or(ENETUNREACH)?.bytes(12))])
            }
            NEWROUTE => {
                let e = entry(12)?;
                if e.u32(4).is_some_and(|i| !self.has_link(i)) {
                    return Err(ENODEV);
                }
                let key = |r: &Entry| (r.family(), r.head[1], r.head[3], r.table(), r.get(1).map(<[u8]>::to_vec), r.u32(6).unwrap_or(0));
                match self.routes.iter().position(|r| key(r) == key(&e)) {
                    Some(_) if flags & F_EXCL != 0 => return Err(EEXIST),
                    Some(k) if flags & F_REPLACE != 0 => self.routes[k] = e.clone(),
                    Some(_) if flags & F_APPEND == 0 => return Err(EEXIST),
                    None if flags & F_CREATE == 0 => return Err(ENOENT),
                    _ => self.routes.push(e.clone()),
                }
                self.announce(route_group(&e), NEWROUTE, &e.bytes(12));
                Ok(Vec::new())
            }
            DELROUTE => {
                let mut e = entry(12)?;
                if e.table() == 0 {
                    e.head[4] = 254; // the main table
                }
                let at = self.routes.iter().position(|r| r.head[1] == e.head[1] && r.matches(&e, &[2, 3, 5, 7])).ok_or(ESRCH)?;
                let r = self.routes.remove(at);
                self.announce(route_group(&r), DELROUTE, &r.bytes(12));
                Ok(Vec::new())
            }
            // Neighbours, queues, filters: nothing to list, changes accepted.
            _ => Ok(Vec::new()),
        }
    }
}

/// The multicast group a route's changes are announced to.
fn route_group(r: &Entry) -> u32 {
    if r.family() == AF_INET { 7 } else { 11 }
}

/// A network interface.
pub struct Link {
    pub index: u32,
    pub name: String,
    /// ARPHRD_*.
    pub kind: u16,
    /// IFF_*.
    pub flags: u32,
    pub mtu: u32,
}

const UP: u32 = 1;
const RUNNING: u32 = 0x40;
const LOWER_UP: u32 = 0x1_0000;

impl Link {
    /// Change the flags in `mask` that can be: up, all-multicast, promiscuous
    /// and multicast. What is up also runs.
    pub fn set_flags(&mut self, flags: u32, mask: u32) {
        let mask = mask & 0x1301;
        self.flags = self.flags & !mask | flags & mask;
        let runs = RUNNING | LOWER_UP;
        self.flags = if self.flags & UP != 0 { self.flags | runs } else { self.flags & !runs };
    }

    pub fn mac(&self) -> [u8; 6] {
        if self.index == ETH1 { MAC } else { [0; 6] }
    }

    /// `struct ifinfomsg` and attributes.
    fn bytes(&self) -> Vec<u8> {
        let mut b = vec![0, 0];
        b.extend(self.kind.to_le_bytes());
        b.extend(self.index.to_le_bytes());
        b.extend(self.flags.to_le_bytes());
        b.extend([0; 4]);
        // Name, MTU, queue length, operational state (unknown), queueing,
        // hardware and broadcast address (a tunnel has none).
        let name = [self.name.as_bytes(), &[0]].concat();
        let mut attrs = Entry::new([0; 12], &[(3, &name), (4, &self.mtu.to_le_bytes()), (13, &1000u32.to_le_bytes()), (16, &[0]), (6, b"noqueue\0")]);
        if self.kind != ARPHRD_NONE {
            let eth1 = self.index == ETH1;
            attrs.attrs.extend([(1, if eth1 { MAC.to_vec() } else { vec![0; 6] }), (2, vec![if eth1 { 0xff } else { 0 }; 6])]);
        }
        if self.index == ETH1 {
            // Up or down, and the cable is always in.
            attrs.attrs[3].1 = vec![if self.flags & UP != 0 { 6 } else { 2 }];
            attrs.attrs.push((33, vec![1]));
        }
        b.extend(attrs.bytes(0));
        b
    }
}

/// An open `/dev/tun`, and the interface it made: that goes when this is
/// closed. No packets come out of it, and those written are dropped.
pub struct Tun {
    net: Rc<RefCell<Net>>,
    index: Cell<u32>,
}

impl Tun {
    pub fn new(net: Rc<RefCell<Net>>) -> Rc<Tun> {
        Rc::new(Tun { net, index: Cell::new(0) })
    }

    /// `TUNSETIFF`: the name it got. A `%d` in it becomes a free number.
    pub fn attach(&self, name: &str) -> Result<String, i64> {
        if self.index.get() != 0 {
            return Err(EINVAL as i64);
        }
        let mut net = self.net.borrow_mut();
        let name = if name.is_empty() { "tun%d" } else { name };
        let name = match name.contains("%d") {
            true => (0..).map(|n: u32| name.replacen("%d", &n.to_string(), 1)).find(|n| net.link_named(n).is_none()).unwrap(),
            false if net.link_named(name).is_some() => return Err(16), // EBUSY
            false => name.to_string(),
        };
        if name.len() > 15 {
            return Err(EINVAL as i64);
        }
        net.last_link += 1;
        let index = net.last_link;
        // Point to point, no ARP, multicast.
        net.links.push(Link { index, name: name.clone(), kind: ARPHRD_NONE, flags: 0x1090, mtu: 1500 });
        self.index.set(index);
        Ok(name)
    }

    /// The name of the interface, if there is one yet.
    pub fn name(&self) -> Option<String> {
        self.net.borrow().links.iter().find(|l| l.index == self.index.get()).map(|l| l.name.clone())
    }
}

impl Drop for Tun {
    fn drop(&mut self) {
        let index = self.index.get();
        if index != 0 {
            let mut net = self.net.borrow_mut();
            net.links.retain(|l| l.index != index);
            net.addrs.retain(|a| a.head[4..8] != index.to_le_bytes());
            net.routes.retain(|r| r.u32(4) != Some(index));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

#[test]
    fn a_tunnel_lives_as_long_as_its_file() {
        let net = Rc::new(RefCell::new(Net::default()));
        let tun = Tun::new(net.clone());
        assert_eq!(tun.attach("lo"), Err(16));
        assert_eq!(tun.attach("wpan%d"), Ok("wpan0".into()));
        assert_eq!(tun.attach("other"), Err(22), "one each");
        let index = net.borrow_mut().link_named("wpan0").unwrap().index;
        // Bring it up with another MTU, then give it an address.
        let up = [&[0; 4][..], &index.to_le_bytes(), &1u32.to_le_bytes(), &1u32.to_le_bytes(), &[8, 0, 4, 0, 0, 5, 0, 0]].concat();
        ask(&mut net.borrow_mut(), SETLINK, F_ACK, &up);
        let l = net.borrow_mut();
        assert!(l.links[3].flags & (UP | RUNNING) == UP | RUNNING && l.links[3].mtu == 1280);
        drop(l);
        let addr = [&[AF_INET6, 64, 0, 0][..], &index.to_le_bytes(), &[20, 0, 1, 0], &[7; 16]].concat();
        ask(&mut net.borrow_mut(), NEWADDR, F_ACK | F_CREATE, &addr);
        assert_eq!(net.borrow().addrs.len(), 3);
        drop(tun);
        assert!(net.borrow().links.len() == 3 && net.borrow().addrs.len() == 2);
    }

    fn ask(n: &mut Net, ty: u16, flags: u16, body: &[u8]) -> Vec<(u16, Vec<u8>)> {
        let mut m = (16 + body.len() as u32).to_le_bytes().to_vec();
        m.extend(ty.to_le_bytes());
        m.extend((flags | F_REQUEST).to_le_bytes());
        m.extend(7u32.to_le_bytes());
        m.extend(0u32.to_le_bytes());
        m.extend(body);
        let mut v = Vec::new();
        for d in n.request(ROUTE, 42, &m) {
            let mut d = &d[..];
            while !d.is_empty() {
                let len = u32::from_le_bytes(d[..4].try_into().unwrap()) as usize;
                assert_eq!(d[8..16], [7, 0, 0, 0, 42, 0, 0, 0], "sequence and port");
                v.push((u16::from_le_bytes([d[4], d[5]]), d[16..len].to_vec()));
                d = &d[len.next_multiple_of(4)..];
            }
        }
        v
    }

    /// The error of a request that asks for an acknowledgement.
    fn change(n: &mut Net, ty: u16, flags: u16, body: &[u8]) -> i32 {
        let v = ask(n, ty, flags | F_ACK, body);
        assert_eq!((v.len(), v[0].0), (1, NLMSG_ERROR));
        assert_eq!(v[0].1[8..10], ty.to_le_bytes(), "the request's header");
        -i32::from_le_bytes(v[0].1[..4].try_into().unwrap())
    }

    /// What netd's RouteController does when it starts.
    #[test]
    fn rules_are_flushed_and_installed() {
        let mut n = Net::default();
        let all = ask(&mut n, GETRULE, F_DUMP, &[AF_INET]);
        assert_eq!(all.last().unwrap().0, NLMSG_DONE);
        let old: Vec<_> = all.iter().filter(|m| m.0 == NEWRULE).map(|m| m.1.clone()).collect();
        assert_eq!(old.len(), 3);
        for r in &old[1..] {
            assert_eq!(change(&mut n, DELRULE, 0, r), 0);
        }
        assert_eq!(change(&mut n, DELRULE, 0, &old[1]), ENOENT);
        let rule = |prio: u32, table: u32| Entry::new([AF_INET, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0], &[(6, &prio.to_le_bytes()), (15, &table.to_le_bytes()), (10, &3u32.to_le_bytes())]).bytes(12);
        for (p, t) in [(31000, 97), (10000, 99)] {
            assert_eq!(change(&mut n, NEWRULE, F_CREATE | F_EXCL, &rule(p, t)), 0);
        }
        assert_eq!(change(&mut n, NEWRULE, F_CREATE | F_EXCL, &rule(10000, 99)), EEXIST);
        let now = ask(&mut n, GETRULE, F_DUMP, &[AF_INET]);
        assert_eq!(now.len(), 4);
        assert!(now[1].1 == rule(10000, 99) && now[2].1 == rule(31000, 97), "by priority");
        assert_eq!(ask(&mut n, GETRULE, F_DUMP, &[AF_INET6]).len(), 3, "the other family's are untouched");
        // Delete by priority alone.
        let any = Entry::new([AF_INET, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], &[(6, &10000u32.to_le_bytes())]).bytes(12);
        assert_eq!((change(&mut n, DELRULE, 0, &any), change(&mut n, DELRULE, 0, &any)), (0, ENOENT));
    }

    #[test]
    fn changes_are_announced() {
        let mut n = Net::default();
        let p = crate::ipc::Pipe::new(true);
        let reader = crate::ipc::PipeEnd::new(&p, false);
        // Links and IPv4 addresses and routes.
        n.listen(ROUTE, 5, 1 | 1 << 4 | 1 << 6, 0, || crate::ipc::PipeEnd::new(&p, true));
        let heard = || {
            let mut b = [0; 512];
            reader.read(&mut b, true).ok().map(|_| u16::from_le_bytes([b[4], b[5]]))
        };
        assert!(!n.online());
        n.set_flags(ETH1, UP, UP);
        assert!(n.online() && heard() == Some(NEWLINK));
        let addr = Entry { head: [AF_INET, 24, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0], attrs: vec![(2, vec![10, 0, 2, 15])] }.bytes(8);
        assert_eq!((change(&mut n, NEWADDR, F_CREATE, &addr), heard()), (0, Some(NEWADDR)));
        assert_eq!(n.address(ETH1), Some(([10, 0, 2, 15], 24)));
        let route = Entry::new([AF_INET, 0, 0, 0, 0, 4, 0, 1, 0, 0, 0, 0], &[(15, &1003u32.to_le_bytes()), (4, &ETH1.to_le_bytes())]).bytes(12);
        assert_eq!((change(&mut n, NEWROUTE, F_CREATE, &route), heard()), (0, Some(NEWROUTE)));
        n.set_flags(ETH1, 0, UP);
        assert_eq!((heard(), heard()), (Some(NEWLINK), Some(DELROUTE)), "its routes go too");
        // Not after leaving the group, nor once the reader is gone.
        n.listen(ROUTE, 5, 0, 1, || unreachable!());
        n.set_flags(ETH1, UP, UP);
        assert_eq!(heard(), None);
        drop(reader);
        assert_eq!(change(&mut n, DELADDR, 0, &addr), 0);
        assert!(n.listeners.is_empty());
    }

    #[test]
    fn routes_and_links() {
        let mut n = Net::default();
        let route = |oif: u32| Entry::new([AF_INET, 0, 0, 0, 0, 4, 0, 1, 0, 0, 0, 0], &[(15, &1003u32.to_le_bytes()), (4, &oif.to_le_bytes())]).bytes(12);
        assert_eq!(change(&mut n, NEWROUTE, F_CREATE | F_EXCL, &route(9)), ENODEV);
        assert_eq!(change(&mut n, NEWROUTE, F_CREATE | F_EXCL, &route(LO)), 0);
        assert_eq!(change(&mut n, NEWROUTE, F_CREATE | F_EXCL, &route(LO)), EEXIST);
        assert_eq!(change(&mut n, NEWROUTE, F_CREATE | F_REPLACE, &route(LO)), 0);
        assert_eq!(ask(&mut n, GETROUTE, F_DUMP, &[AF_INET]).len(), 4);
        assert_eq!((change(&mut n, DELROUTE, 0, &route(LO)), change(&mut n, DELROUTE, 0, &route(LO))), (0, ESRCH));
        let to = |a: [u8; 4]| Entry::new([AF_INET, 32, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], &[(1, &a)]).bytes(12);
        assert_eq!(ask(&mut n, GETROUTE, 0, &to([127, 0, 0, 1]))[0].0, NEWROUTE);
        assert_eq!(change(&mut n, GETROUTE, 0, &to([8, 8, 8, 8])), ENETUNREACH);
        // Links: all, by index, one that isn't there.
        let v = ask(&mut n, GETLINK, F_DUMP, &[0; 16]);
        assert_eq!((v.len(), v[1].0, v[3].0), (4, NEWLINK, NLMSG_DONE));
        assert_eq!(v[0].1[4..8], LO.to_le_bytes());
        let mut link = [0; 16];
        link[4] = 1;
        assert_eq!(ask(&mut n, GETLINK, 0, &link).len(), 1);
        link[4] = 9;
        assert_eq!(change(&mut n, GETLINK, 0, &link), ENODEV);
        assert_eq!(ask(&mut n, GETADDR, F_DUMP, &[0; 8]).len(), 3);
        // Malformed requests don't get far.
        assert_eq!(change(&mut n, NEWROUTE, F_CREATE, &[2]), EINVAL);
        assert!(n.request(ROUTE, 1, &[255; 20]).is_empty() && n.request(ROUTE, 1, &[1]).is_empty());
        // Other families: a dump is empty, a command is acknowledged.
        let m = [20u32.to_le_bytes(), [20, 0, 1, 3], [0; 4], [0; 4], [0; 4]].concat();
        assert_eq!(n.request(4, 1, &m)[0][4], NLMSG_DONE as u8);
    }
}
