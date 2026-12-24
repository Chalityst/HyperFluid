//! The guest's network: two virtio network cards, and behind the second a
//! small router ([`Router`]) whose other side is the host's sockets.
//!
//! Android's Ethernet service looks after `eth1`; `eth0` belongs to the
//! modem, so the first card is there without a cable. The router hands out
//! the address (DHCP), answers for the name server and ends every TCP
//! connection itself: what the guest sends goes out on a connection of the
//! host's, so nothing about the host's network has to change. Only IPv4
//! goes out, and nothing comes in that wasn't asked for.

use super::pci::{Settings, Virtio, Worker};
use super::Ram;
use crate::inet::{self, sys, DNS, GATEWAY, GUEST};
use crate::whp::Interrupter;
use std::collections::{HashMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Their PCI slots.
const SLOTS: [u8; 2] = [13, 14];
const MAC: [u8; 6] = [2, 0x15, 0xb2, 0, 0, 1];
const ROUTER: [u8; 6] = [2, 0x15, 0xb2, 0, 0, 2];

const F_CSUM: u64 = 1;
const F_GUEST_CSUM: u64 = 1 << 1;
const F_MAC: u64 = 1 << 5;
const F_GUEST_TSO4: u64 = 1 << 7;
const F_HOST_TSO4: u64 = 1 << 11;
const F_MRG_RXBUF: u64 = 1 << 15;
const F_STATUS: u64 = 1 << 16;
/// The header before each packet.
const HEADER: usize = 12;
/// The guest's smallest buffer (for a packet of 1500 bytes).
const BUFFER: usize = 1500;

const ETH: usize = 14;
const IP: usize = 20;
const TCP: usize = 20;
const MTU: usize = 1500;
/// The most data in one piece for the guest (it cuts it up itself).
const PIECE: usize = 60000;
/// What a connection holds for the guest, and takes from it ahead.
const HOLD: usize = 1 << 20;
const SCALE: u8 = 7;
/// Connections and UDP ports at a time; then the ones idle longest go.
const MOST: usize = 1024;

const FIN: u8 = 1;
const SYN: u8 = 2;
const RST: u8 = 4;
const PSH: u8 = 8;
const ACK: u8 = 16;

/// Start both cards (or none: `HF_NET=0`).
pub fn start(ram: Ram, irq: Interrupter) -> Vec<Arc<Virtio>> {
    if !inet::on() {
        return Vec::new();
    }
    let all: Vec<_> = SLOTS.iter().enumerate().map(|(i, &slot)| {
        let mut c = [0u8; 64];
        c[..6].copy_from_slice(&MAC);
        c[5] = MAC[5] + 4 * i as u8;
        c[6] = i as u8; // is there a cable?
        let features = F_CSUM | F_GUEST_CSUM | F_MAC | F_GUEST_TSO4 | F_HOST_TSO4 | F_MRG_RXBUF | F_STATUS;
        Virtio::new(slot, (1, 2), features, Settings::Fixed(c), 2, ram, irq)
    }).collect();
    let mut w = Worker::new(all[0].clone());
    std::thread::spawn(move || loop {
        w.wait(None);
        while let Some(r) = w.take(1) {
            w.done(1, &r, 0);
        }
        w.tell(1);
    });
    let dev = all[1].clone();
    std::thread::spawn(move || serve(dev, ram));
    all
}

/// The router's thread: between the card's queues and the host's sockets.
fn serve(dev: Arc<Virtio>, ram: Ram) {
    let bell = sys::Bell::new();
    dev.ring_too(bell);
    let mut w = Worker::new(dev);
    let mut r = Router::new(inet::outside);
    let trace = std::env::var("HF_NET").is_ok_and(|v| v == "2");
    let mut packet = Vec::new();
    loop {
        if !w.wait(Some(Duration::ZERO)) {
            r = Router::new(inet::outside);
            r.trace = trace;
        }
        // From the guest.
        let mut any = false;
        while let Some(q) = w.take(1) {
            packet.clear();
            for &(at, len, _) in &q.parts {
                packet.extend_from_slice(ram.bytes(at, len).unwrap_or_default());
            }
            w.done(1, &q, 0);
            any = true;
            if packet.len() > HEADER {
                if trace {
                    let p = &packet[HEADER..];
                    eprintln!("[net] from the guest: {} bytes, {:02x?}", p.len(), &p[..p.len().min(54)]);
                }
                r.take(&packet[HEADER..]);
            }
        }
        if any {
            w.tell(1);
        }
        // To the guest, as much as it has room for.
        let offload = w.accepted() & (F_GUEST_TSO4 | F_GUEST_CSUM) == F_GUEST_TSO4 | F_GUEST_CSUM;
        r.whole = !offload;
        let mut any = false;
        loop {
            if r.out.is_empty() {
                r.go(8);
            }
            let Some(p) = r.out.front() else { break };
            if w.spare(0) < (p.bytes.len() + HEADER).div_ceil(BUFFER) {
                break;
            }
            let p = r.out.pop_front().unwrap();
            hand(&mut w, ram, &p);
            any = true;
        }
        if any {
            w.tell(0);
        }
        if bell.wait(r.patience()) {
            r.host();
        }
        r.time();
    }
}

/// Put a packet in the guest's buffers.
fn hand(w: &mut Worker, ram: Ram, p: &Packet) {
    let mut h = [0u8; HEADER];
    if let Some((start, offset)) = p.sum {
        h[0] = 1; // the checksum is the receiver's to finish (or to ignore)
        h[6..8].copy_from_slice(&(start as u16).to_le_bytes());
        h[8..10].copy_from_slice(&(offset as u16).to_le_bytes());
    }
    if p.piece > 0 {
        h[1] = 1; // several TCP segments in one, over IPv4
        h[2..4].copy_from_slice(&((ETH + IP + TCP) as u16).to_le_bytes());
        h[4..6].copy_from_slice(&p.piece.to_le_bytes());
    }
    let (mut used, mut first) = (Vec::new(), None);
    let mut left = &p.bytes[..];
    while !left.is_empty() || used.is_empty() {
        let Some(r) = w.take(0) else { break };
        let mut n = 0;
        for &(at, len, _) in &r.parts {
            let Some(mut b) = ram.bytes(at, len) else { continue };
            if first.is_none() && b.len() >= HEADER {
                b[..HEADER].copy_from_slice(&h);
                first = Some(at);
                b = &mut b[HEADER..];
                n += HEADER;
            }
            let k = b.len().min(left.len());
            b[..k].copy_from_slice(&left[..k]);
            left = &left[k..];
            n += k;
        }
        used.push((r, n as u32));
    }
    if let Some(at) = first {
        ram.put(at + 10, used.len() as u16);
    }
    w.done_all(0, &used);
}

/// An Ethernet packet for the guest.
#[derive(Default)]
struct Packet {
    bytes: Vec<u8>,
    /// Larger than a real one: to be seen as pieces of this size.
    piece: u16,
    /// Where the checksum starts to count, and where from there it is, if
    /// it is left out.
    sum: Option<(usize, usize)>,
}

/// The internet's checksum, without the final flip.
fn add(mut sum: u32, b: &[u8]) -> u32 {
    for c in b.chunks(2) {
        sum += (c[0] as u32) << 8 | c.get(1).copied().unwrap_or(0) as u32;
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

/// `a` is after `b` (numbers go around).
fn after(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

/// A connection of the guest's: its port, and whom it called.
type Key = (u16, SocketAddrV4);

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    /// The host is connecting,
    Calling,
    /// has connected,
    Answered,
    /// the guest was told,
    Greeted,
    /// and heard it.
    Open,
}

struct Link {
    host: sys::Socket,
    stage: Stage,
    /// The host's side may have something, or takes something.
    readable: bool,
    writable: bool,
    /// Everything has come from the host.
    ended: bool,
    /// The guest acknowledged the end.
    closed: bool,
    // To the guest: `out` starts at number `una`, `nxt` is what is sent
    // next, `max` the end of what was ever sent.
    out: VecDeque<u8>,
    una: u32,
    nxt: u32,
    max: u32,
    window: u32,
    scale: u8,
    /// Did the guest offer a scale?
    scales: bool,
    piece: usize,
    again: u32,
    since: Instant,
    tries: u32,
    // From the guest: the number expected next, what the host has yet to
    // take, the window the guest was told last.
    rcv: u32,
    back: VecDeque<u8>,
    told: u32,
    /// The guest is done sending; the host was told.
    done: bool,
    shut: bool,
    answer: bool,
    used: Instant,
}

impl Link {
    fn room(&self) -> u32 {
        (HOLD - self.back.len().min(HOLD)) as u32
    }

    /// The window to tell the guest.
    fn announce(&mut self) -> u16 {
        // (Without a scale it can't be told more.)
        let w = if self.scales { self.room() >> SCALE } else { self.room() }.min(65535);
        self.told = if self.scales { w << SCALE } else { w };
        w as u16
    }

    /// Everything is over, on both sides.
    fn over(&self) -> bool {
        self.shut && self.closed && !self.answer
    }

    /// Data (or the end) is on its way, and not acknowledged.
    fn waits(&self) -> bool {
        self.una != self.max || (self.stage == Stage::Open && !self.out.is_empty())
    }

    /// Move data between the host's socket and the buffers. False: broken.
    fn host(&mut self) -> bool {
        while self.writable && !self.back.is_empty() {
            match self.host.send(self.back.as_slices().0) {
                Ok(n) => drop(self.back.drain(..n)),
                Err(11) => self.writable = false,
                Err(_) => return false,
            }
        }
        if self.done && self.back.is_empty() && !self.shut {
            self.host.shutdown(1);
            self.shut = true;
        }
        if !self.readable || self.ended || self.out.len() >= HOLD {
            return true;
        }
        let mut b = [0u8; 32768];
        while self.readable && !self.ended && self.out.len() < HOLD {
            match self.host.recv(&mut b, false) {
                Ok(0) => self.ended = true,
                Ok(n) => self.out.extend(&b[..n]),
                Err(11) => self.readable = false,
                Err(_) => return false,
            }
        }
        true
    }
}

/// A UDP port of the guest's, on the host.
struct Port {
    host: sys::Socket,
    /// The host's name server, if this is for it.
    server: Option<SocketAddrV4>,
    used: Instant,
}

struct Router {
    /// The host's address for one the guest names.
    find: fn(SocketAddrV4) -> Result<SocketAddrV4, i64>,
    out: VecDeque<Packet>,
    links: HashMap<Key, Link>,
    /// By port, and whether it asks the name server.
    ports: HashMap<(u16, bool), Port>,
    /// The guest wants finished packets of the usual size.
    whole: bool,
    trace: bool,
    count: u16,
    looked: Instant,
}

impl Router {
    fn new(find: fn(SocketAddrV4) -> Result<SocketAddrV4, i64>) -> Router {
        Router { find, out: VecDeque::new(), links: HashMap::new(), ports: HashMap::new(), whole: false, trace: false, count: 0, looked: Instant::now() }
    }

    /// A packet from the guest.
    fn take(&mut self, p: &[u8]) {
        if p.len() < ETH {
            return;
        }
        let (kind, p) = (u16_at(p, 12), &p[ETH..]);
        match kind {
            0x0806 if p.len() >= 28 && p[..8] == [0, 1, 8, 0, 6, 4, 0, 1] => {
                // Who has this address? The router has all but the guest's.
                // (Asking for its own is how it checks that it is free.)
                let (from, to) = (&p[14..18], &p[24..28]);
                if to != GUEST.octets() && to != from {
                    let a = [&[0, 1, 8, 0, 6, 4, 0, 2][..], &ROUTER, to, &p[8..14], from].concat();
                    self.frame(0x0806, &a);
                }
            }
            0x0800 if p.len() >= IP && p[0] >> 4 == 4 => {
                let (head, len) = ((p[0] & 15) as usize * 4, u16_at(p, 2) as usize);
                // (Pieces of a packet: nobody the router serves sends any.)
                if head < IP || len < head || p.len() < len || u16_at(p, 6) & 0x3fff != 0 {
                    return;
                }
                let to = Ipv4Addr::from(u32_at(p, 16));
                let d = &p[head..len];
                match p[9] {
                    1 if d.len() >= 8 && d[0] == 8 && (to == GATEWAY || to == DNS) => {
                        let mut r = d.to_vec();
                        r[0] = 0;
                        r[2..4].fill(0);
                        let sum = !(add(0, &r) as u16);
                        r[2..4].copy_from_slice(&sum.to_be_bytes());
                        self.ip(1, to, GUEST, &r);
                    }
                    6 if d.len() >= TCP => self.tcp(to, d),
                    17 if d.len() >= 8 => {
                        let n = (u16_at(d, 4) as usize).clamp(8, d.len());
                        self.udp(u16_at(d, 0), SocketAddrV4::new(to, u16_at(d, 2)), &d[8..n]);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn frame(&mut self, kind: u16, d: &[u8]) {
        let bytes = [&MAC_OF_GUEST[..], &ROUTER, &kind.to_be_bytes(), d].concat();
        self.out.push_back(Packet { bytes, ..Default::default() });
    }

    fn header(&mut self, kind: u8, from: Ipv4Addr, to: Ipv4Addr, len: usize, part: u16) -> [u8; IP] {
        let mut h = [0u8; IP];
        h[0] = 0x45;
        h[2..4].copy_from_slice(&((IP + len) as u16).to_be_bytes());
        h[4..6].copy_from_slice(&self.count.to_be_bytes());
        h[6..8].copy_from_slice(&part.to_be_bytes());
        (h[8], h[9]) = (64, kind);
        h[12..16].copy_from_slice(&from.octets());
        h[16..20].copy_from_slice(&to.octets());
        let sum = !(add(0, &h) as u16);
        h[10..12].copy_from_slice(&sum.to_be_bytes());
        h
    }

    /// An IP packet for the guest, in pieces if it must be.
    fn ip(&mut self, kind: u8, from: Ipv4Addr, to: Ipv4Addr, d: &[u8]) {
        self.count = self.count.wrapping_add(1);
        let most = (MTU - IP) & !7;
        let n = d.len().div_ceil(most).max(1);
        for i in 0..n {
            let part = &d[i * most..d.len().min((i + 1) * most)];
            let more = if i + 1 < n { 0x2000 } else { 0 };
            let h = self.header(kind, from, to, part.len(), more | (i * most / 8) as u16);
            self.frame(0x0800, &[&h[..], part].concat());
        }
    }

    fn udp_out(&mut self, from: SocketAddrV4, to: (Ipv4Addr, u16), d: &[u8]) {
        let len = (d.len() + 8) as u16;
        let mut u = Vec::with_capacity(d.len() + 8);
        for v in [from.port(), to.1, len, 0] {
            u.extend(v.to_be_bytes());
        }
        u.extend(d);
        let sum = add(add(add(17 + len as u32, &from.ip().octets()), &to.0.octets()), &u);
        // (0 would mean there is none.)
        let sum = if sum == 0xffff { 0xffff } else { !(sum as u16) };
        u[6..8].copy_from_slice(&sum.to_be_bytes());
        self.ip(17, *from.ip(), to.0, &u);
    }

    fn udp(&mut self, port: u16, to: SocketAddrV4, d: &[u8]) {
        let ip = to.ip();
        if to.port() == 67 {
            return self.dhcp(d);
        }
        if ip.is_multicast() || ip.is_broadcast() || (ip.octets()[..3] == GUEST.octets()[..3] && *ip != DNS) {
            return; // nobody hears it
        }
        let Ok(real) = (self.find)(to) else { return };
        let key = (port, *ip == DNS);
        if !self.ports.contains_key(&key) {
            if self.ports.len() >= MOST {
                let old = self.ports.iter().min_by_key(|p| p.1.used).map(|p| *p.0);
                old.map(|k| self.ports.remove(&k));
            }
            let Ok(host) = sys::Socket::new(false) else { return };
            self.ports.insert(key, Port { host, server: None, used: Instant::now() });
        }
        let p = self.ports.get_mut(&key).unwrap();
        p.used = Instant::now();
        p.server = key.1.then_some(real);
        let _ = p.host.send_to(d, real);
    }

    /// The guest asks for its address.
    fn dhcp(&mut self, d: &[u8]) {
        if d.len() < 241 || d[0] != 1 || d[236..240] != [99, 130, 83, 99] {
            return;
        }
        let mut o = &d[240..];
        let mut kind = 0;
        while let [code, rest @ ..] = o {
            match (code, rest) {
                (0, _) => o = rest,
                (255, _) | (_, []) => break,
                (_, [n, rest @ ..]) => {
                    if (*code, *n) == (53, 1) {
                        kind = rest.first().copied().unwrap_or(0);
                    }
                    o = rest.get(*n as usize..).unwrap_or_default();
                }
            }
        }
        let kind = match kind {
            1 => 2, // looking: an offer
            3 => 5, // asking: it is yours
            _ => return,
        };
        if self.trace {
            eprintln!("[net] address asked for: answer {kind}");
        }
        let mut r = vec![0u8; 240];
        r[..4].copy_from_slice(&[2, 1, 6, 0]);
        r[4..8].copy_from_slice(&d[4..8]);
        r[10..12].copy_from_slice(&d[10..12]);
        r[16..20].copy_from_slice(&GUEST.octets());
        r[20..24].copy_from_slice(&GATEWAY.octets());
        r[28..44].copy_from_slice(&d[28..44]);
        r[236..240].copy_from_slice(&d[236..240]);
        r.extend([53, 1, kind]);
        for (code, ip) in [(54, GATEWAY), (1, Ipv4Addr::new(255, 255, 255, 0)), (3, GATEWAY), (6, DNS)] {
            r.extend([code, 4]);
            r.extend(ip.octets());
        }
        r.extend([51, 4]);
        r.extend((30 * 86400u32).to_be_bytes());
        r.push(255);
        r.resize(300, 0);
        self.udp_out(SocketAddrV4::new(GATEWAY, 67), (Ipv4Addr::BROADCAST, 68), &r);
    }

    /// A TCP segment for the guest; `d` is its data (at most [`PIECE`]).
    fn segment(&mut self, key: Key, flags: u8, (seq, ack, window): (u32, u32, u16), options: &[u8], d: (&[u8], &[u8]), piece: usize) {
        let (from, len) = (key.1, d.0.len() + d.1.len());
        self.count = self.count.wrapping_add(1);
        let tcp = TCP + options.len() + len;
        let h = self.header(6, *from.ip(), GUEST, tcp, 0x4000);
        let mut b = Vec::with_capacity(ETH + IP + tcp);
        b.extend(MAC_OF_GUEST);
        b.extend(ROUTER);
        b.extend([8, 0]);
        b.extend(h);
        b.extend(from.port().to_be_bytes());
        b.extend(key.0.to_be_bytes());
        b.extend(seq.to_be_bytes());
        b.extend(ack.to_be_bytes());
        b.extend([((TCP + options.len()) / 4 << 4) as u8, flags]);
        b.extend(window.to_be_bytes());
        b.extend([0; 4]);
        b.extend(options);
        b.extend(d.0);
        b.extend(d.1);
        let mut sum = add(add(6 + tcp as u32, &from.ip().octets()), &GUEST.octets());
        let at = ETH + IP;
        if self.whole {
            sum = !add(sum, &b[at..]) & 0xffff;
        }
        b[at + 16..at + 18].copy_from_slice(&(sum as u16).to_be_bytes());
        self.out.push_back(Packet { bytes: b, piece: if len > piece { piece as u16 } else { 0 }, sum: (!self.whole).then_some((at, 16)) });
    }

    fn tcp(&mut self, to: Ipv4Addr, s: &[u8]) {
        let key = (u16_at(s, 0), SocketAddrV4::new(to, u16_at(s, 2)));
        let (seq, ack, flags) = (u32_at(s, 4), u32_at(s, 8), s[13]);
        let head = (s[12] >> 4) as usize * 4;
        if head < TCP || head > s.len() {
            return;
        }
        let d = &s[head..];
        let len = d.len() as u32 + (flags & FIN != 0) as u32 + (flags & SYN != 0) as u32;
        if flags & RST != 0 {
            self.links.remove(&key);
            return;
        }
        if flags & (SYN | ACK) == SYN {
            if self.links.contains_key(&key) {
                return; // it asks again: the host is still at it
            }
            match self.call(key, seq, u16_at(s, 14), &s[TCP..head]) {
                Ok(link) => drop(self.links.insert(key, link)),
                Err(e) => {
                    if self.trace {
                        eprintln!("[net] {}: error {e}", key.1);
                    }
                    self.segment(key, RST | ACK, (0, seq.wrapping_add(1), 0), &[], (&[], &[]), 0);
                }
            }
            return;
        }
        let Some(l) = self.links.get_mut(&key).filter(|l| l.stage != Stage::Calling) else {
            // Nothing the router knows of.
            let n = if flags & ACK != 0 { (ack, 0, 0) } else { (0, seq.wrapping_add(len), 0) };
            self.segment(key, if flags & ACK != 0 { RST } else { RST | ACK }, n, &[], (&[], &[]), 0);
            return;
        };
        l.used = Instant::now();
        if flags & ACK != 0 {
            let window = (u16_at(s, 14) as u32) << l.scale;
            if matches!(l.stage, Stage::Answered | Stage::Greeted) {
                if l.stage == Stage::Answered || ack != l.max {
                    return;
                }
                (l.stage, l.una) = (Stage::Open, ack);
                (l.tries, l.since) = (0, l.used);
            } else if after(ack, l.una) && !after(ack, l.max) {
                let n = ack.wrapping_sub(l.una) as usize;
                // (One more than there is: the end was acknowledged too.)
                l.closed |= n > l.out.len();
                l.out.drain(..n.min(l.out.len()));
                l.una = ack;
                if after(ack, l.nxt) {
                    l.nxt = ack;
                }
                (l.again, l.tries, l.since) = (0, 0, l.used);
            } else if ack == l.una && len == 0 && window == l.window && l.nxt != l.una {
                l.again += 1;
                if l.again == 3 {
                    l.nxt = l.una; // a piece was lost: from there again
                }
            }
            if l.window == 0 && window > 0 {
                l.since = l.used;
            }
            l.window = window;
        }
        if len > 0 {
            l.answer = true;
            let old = l.rcv.wrapping_sub(seq);
            // (Something before it is missing: the answer says what.)
            if old < len && !l.done {
                l.back.extend(d.get(old as usize..).unwrap_or_default());
                l.rcv = seq.wrapping_add(len);
                l.done = flags & FIN != 0;
            }
        }
    }

    /// The guest calls someone: so does the host.
    fn call(&mut self, key: Key, seq: u32, window: u16, options: &[u8]) -> Result<Link, i64> {
        let real = (self.find)(key.1)?;
        if self.links.len() >= MOST {
            let old = self.links.iter().min_by_key(|l| l.1.used).map(|l| *l.0);
            old.map(|k| self.links.remove(&k));
        }
        let host = sys::Socket::new(true)?;
        host.connect(real)?;
        let (mut piece, mut scale, mut scales) = (536, 0, false);
        let mut o = options;
        while let [code, rest @ ..] = o {
            match (code, rest) {
                (1, _) => {
                    o = rest;
                    continue;
                }
                (0, _) => break,
                (2, [4, a, b, ..]) => piece = u16::from_be_bytes([*a, *b]) as usize,
                (3, [3, n, ..]) => (scale, scales) = ((*n).min(14), true),
                _ => {}
            }
            o = rest.first().and_then(|n| o.get((*n).max(2) as usize..)).unwrap_or_default();
        }
        let clock = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |t| t.as_nanos() as u32);
        let first = clock.wrapping_mul(2654435761) ^ (key.0 as u32) << 12;
        let now = Instant::now();
        Ok(Link {
            host, stage: Stage::Calling, readable: false, writable: false, ended: false, closed: false,
            out: VecDeque::new(), una: first, nxt: first, max: first,
            window: window as u32, scale, scales, piece: piece.clamp(100, MTU - IP - TCP),
            again: 0, since: now, tries: 0,
            rcv: seq.wrapping_add(1), back: VecDeque::new(), told: 0,
            done: false, shut: false, answer: false, used: now,
        })
    }

    /// Something happened on the host's sockets.
    fn host(&mut self) {
        let mut out = Vec::new();
        for (&key, l) in &mut self.links {
            let (e, failed) = l.host.events();
            if e & sys::CONNECT != 0 {
                if failed != 0 {
                    out.push((key, l.rcv, failed));
                    continue;
                }
                l.stage = Stage::Answered;
                l.writable = true;
                l.used = Instant::now();
            }
            l.readable |= e & (sys::READ | sys::CLOSE) != 0;
            l.writable |= e & sys::WRITE != 0;
        }
        for (key, rcv, e) in out {
            if self.trace {
                eprintln!("[net] {}: error {e}", key.1);
            }
            self.links.remove(&key);
            self.segment(key, RST | ACK, (0, rcv, 0), &[], (&[], &[]), 0);
        }
        let mut got = Vec::new();
        let mut b = vec![0u8; 65536];
        for (key, p) in &mut self.ports {
            if p.host.events().0 & sys::READ == 0 {
                continue;
            }
            loop {
                match p.host.recv_from(&mut b, false) {
                    Ok((n, from)) => {
                        let from = if p.server == Some(from) { SocketAddrV4::new(DNS, 53) } else { from };
                        got.push((from, key.0, b[..n].to_vec()));
                        p.used = Instant::now();
                    }
                    Err(104) => {} // an earlier one was refused
                    Err(_) => break,
                }
            }
        }
        for (from, port, d) in got {
            // (A guest that doesn't read loses them, as anywhere.)
            if self.out.len() < 4096 {
                self.udp_out(from, (GUEST, port), &d);
            }
        }
    }

    /// Go on with every connection: at most so many packets for each.
    fn go(&mut self, most: usize) {
        let keys: Vec<Key> = self.links.iter().filter(|(_, l)| matches!(l.stage, Stage::Answered | Stage::Open)).map(|l| *l.0).collect();
        for key in keys {
            let mut l = self.links.remove(&key).unwrap();
            if !l.host() {
                // Broken off.
                self.segment(key, RST | ACK, (l.nxt, l.rcv, 0), &[], (&[], &[]), 0);
                continue;
            }
            if l.stage == Stage::Answered {
                let mut o = vec![2, 4];
                o.extend(((MTU - IP - TCP) as u16).to_be_bytes());
                if l.scales {
                    o.extend([1, 3, 3, SCALE]);
                }
                self.segment(key, SYN | ACK, (l.una, l.rcv, 65535), &o, (&[], &[]), 0);
                l.max = l.una.wrapping_add(1);
                l.nxt = l.max;
                (l.told, l.stage, l.since) = (65535, Stage::Greeted, Instant::now());
                self.links.insert(key, l);
                continue;
            }
            let mut sent = 0;
            let most_data = if self.whole { l.piece } else { PIECE / l.piece * l.piece };
            loop {
                let gone = l.nxt.wrapping_sub(l.una) as usize;
                let room = (l.window as usize).saturating_sub(gone);
                let left = l.out.len().saturating_sub(gone);
                let n = left.min(room).min(most_data);
                // The end: all is sent, and the host has nothing more.
                let end = l.ended && !l.closed && gone + n == l.out.len();
                if sent >= most || (n == 0 && !end) {
                    break;
                }
                let window = l.announce();
                let (a, b) = l.out.as_slices();
                let d = if gone >= a.len() {
                    (&b[gone - a.len()..][..n], &[][..])
                } else {
                    let k = n.min(a.len() - gone);
                    (&a[gone..gone + k], &b[..n - k])
                };
                let flags = ACK | if end { FIN } else { 0 } | if gone + n == l.out.len() { PSH } else { 0 };
                self.segment(key, flags, (l.nxt, l.rcv, window), &[], d, l.piece);
                if gone == 0 {
                    l.since = Instant::now();
                }
                l.nxt = l.nxt.wrapping_add(n as u32 + end as u32);
                if after(l.nxt, l.max) {
                    l.max = l.nxt;
                }
                l.answer = false;
                sent += 1;
            }
            // Room again, after there was little?
            let more = l.scales && l.told < HOLD as u32 / 4 && l.room() > HOLD as u32 / 2;
            if l.answer || more {
                let window = l.announce();
                self.segment(key, ACK, (l.nxt, l.rcv, window), &[], (&[], &[]), 0);
                l.answer = false;
            }
            if !l.over() {
                self.links.insert(key, l);
            }
        }
    }

    /// How long nothing needs doing by itself.
    fn patience(&self) -> Duration {
        let waits = self.links.values().any(|l| l.waits());
        Duration::from_millis(if waits { 200 } else { 20_000 })
    }

    /// What is due by now: send again, and forget what is idle.
    fn time(&mut self) {
        if self.looked.elapsed() < Duration::from_millis(100) {
            return;
        }
        self.looked = Instant::now();
        let mut ask = Vec::new();
        self.links.retain(|key, l| {
            if !l.waits() || l.since.elapsed() < Duration::from_millis(400) * (1 << l.tries.min(5)) {
                return true;
            }
            l.since = Instant::now();
            l.tries += 1;
            if l.stage == Stage::Greeted {
                // The answer to its call was lost.
                (l.stage, l.nxt, l.max) = (Stage::Answered, l.una, l.una);
                return l.tries < 6;
            }
            if l.window == 0 {
                // Its window is closed: is it still? (The answer tells.)
                ask.push((*key, l.una.wrapping_sub(1), l.rcv));
            } else {
                l.nxt = l.una;
            }
            l.tries < 15
        });
        for (key, seq, rcv) in ask {
            self.segment(key, ACK, (seq, rcv, 1024), &[], (&[], &[]), 0);
        }
        self.ports.retain(|k, p| p.used.elapsed() < Duration::from_secs(if k.1 { 20 } else { 180 }));
    }
}

const MAC_OF_GUEST: [u8; 6] = [MAC[0], MAC[1], MAC[2], MAC[3], MAC[4], MAC[5] + 4];

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// A guest that asks and hears: one connection.
    struct Guest {
        r: Router,
        bell: sys::Bell,
        to: SocketAddrV4,
        seq: u32,
        ack: u32,
        got: Vec<u8>,
        flags: u8,
        /// Lose every so many-th packet with data.
        lose: usize,
        n: usize,
    }

    impl Guest {
        fn send(&mut self, flags: u8, d: &[u8]) {
            let mut s = [&40000u16.to_be_bytes()[..], &self.to.port().to_be_bytes(), &self.seq.to_be_bytes(), &self.ack.to_be_bytes()].concat();
            let options: &[u8] = if flags & SYN != 0 { &[2, 4, 5, 0xb4, 1, 3, 3, 7] } else { &[] };
            s.extend([((TCP + options.len()) / 4 << 4) as u8, flags, 0x20, 0, 0, 0, 0, 0]);
            s.extend(options);
            s.extend(d);
            let h = self.r.header(6, GUEST, *self.to.ip(), s.len(), 0);
            let p = [&[0; 12][..], &[8, 0], &h, &s].concat();
            self.r.take(&p);
            self.seq = self.seq.wrapping_add(d.len() as u32 + (flags & (SYN | FIN) != 0) as u32);
        }

        fn hear(&mut self) {
            if self.r.out.is_empty() {
                if self.bell.wait(Duration::from_millis(20)) {
                    self.r.host();
                }
                self.r.time();
                self.r.go(8);
            }
            let mut answer = false;
            while let Some(p) = self.r.out.pop_front() {
                let s = &p.bytes[ETH + IP..];
                assert_eq!(add(0, &p.bytes[ETH..ETH + IP]), 0xffff);
                if self.r.whole {
                    let sum = add(add(6 + s.len() as u32, &self.to.ip().octets()), &GUEST.octets());
                    assert_eq!(add(sum, s), 0xffff);
                    assert!(p.bytes.len() <= ETH + MTU);
                }
                let (seq, flags, d) = (u32_at(s, 4), s[13], &s[(s[12] >> 4) as usize * 4..]);
                self.n += 1;
                if !d.is_empty() && self.lose > 0 && self.n % self.lose == 0 {
                    continue;
                }
                if flags & SYN != 0 {
                    self.ack = seq.wrapping_add(1);
                    answer = true;
                } else if seq == self.ack {
                    self.got.extend(d);
                    self.ack = seq.wrapping_add(d.len() as u32 + (flags & FIN != 0) as u32);
                } else if d.is_empty() {
                    continue;
                } else {
                    answer = true; // something before it is missing
                    continue;
                }
                self.flags |= flags;
                answer |= !d.is_empty() || flags & FIN != 0;
            }
            if answer {
                self.send(ACK, &[]);
            }
        }
    }

    fn talk(whole: bool, lose: usize) {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let std::net::SocketAddr::V4(to) = server.local_addr().unwrap() else { panic!() };
        let sent: Vec<u8> = (0..1_500_000u32).map(|i| (i * 7 / 5) as u8).collect();
        let copy = sent.clone();
        let there = std::thread::spawn(move || {
            let (mut s, _) = server.accept().unwrap();
            let mut b = Vec::new();
            s.read_to_end(&mut b).unwrap();
            assert_eq!(b, b"some words");
            s.write_all(&copy).unwrap();
        });
        let mut r = Router::new(Ok);
        r.whole = whole;
        let mut g = Guest { r, bell: sys::Bell::new(), to, seq: 5, ack: 0, got: Vec::new(), flags: 0, lose, n: 0 };
        g.send(SYN, &[]);
        let begun = Instant::now();
        while g.flags & SYN == 0 {
            g.hear();
            assert!(begun.elapsed().as_secs() < 5);
        }
        g.send(ACK, b"some ");
        g.send(ACK | FIN, b"words");
        while g.flags & FIN == 0 {
            g.hear();
            assert!(begun.elapsed().as_secs() < 20, "{} bytes", g.got.len());
        }
        assert!(g.got == sent, "{} bytes", g.got.len());
        g.r.go(8);
        assert!(g.r.links.is_empty() && g.flags & RST == 0);
        there.join().unwrap();
    }

    #[test]
    fn a_connection_through() {
        talk(false, 0);
        talk(true, 0);
    }

    #[test]
    fn what_is_lost_comes_again() {
        talk(true, 97);
    }

    #[test]
    fn nobody_there_is_told() {
        let to = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 9), 80);
        let mut g = Guest { r: Router::new(inet::outside), bell: sys::Bell::new(), to, seq: 5, ack: 0, got: Vec::new(), flags: 0, lose: 0, n: 0 };
        g.send(SYN, &[]);
        g.hear();
        assert_eq!(g.flags, RST | ACK);
    }

    #[test]
    fn an_address_is_given() {
        let mut r = Router::new(inet::outside);
        let mut d = vec![0u8; 240];
        (d[0], d[4]) = (1, 77);
        d[236..].copy_from_slice(&[99, 130, 83, 99]);
        d.extend([12, 1, 65, 53, 1, 1, 255]);
        r.udp(68, SocketAddrV4::new(Ipv4Addr::BROADCAST, 67), &d);
        let p = r.out.pop_front().unwrap().bytes;
        assert_eq!(add(add(add(17 + p.len() as u32 - 34, &p[26..30]), &p[30..34]), &p[34..]), 0xffff);
        let b = &p[ETH + IP + 8..];
        assert_eq!((b[0], b[4], &b[16..20], &b[240..243]), (2, 77, &GUEST.octets()[..], &[53, 1, 2][..]));
    }
}
