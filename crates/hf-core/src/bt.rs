//! A virtual Bluetooth controller at `/dev/hvc5`, where the emulator
//! image's Bluetooth HAL looks for one.
//!
//! It speaks HCI in H4 framing (a type byte, then the packet) and answers
//! what Android's stack asks while it starts: a dual-mode 4.2 controller
//! with nothing in range. Scans find no devices and connections time out;
//! reaching real devices would need a bridge to the host's Bluetooth.
//! `HF_BT=1` prints the commands.

use crate::waits::{changed, key_of};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

pub const PATH: &str = "/dev/hvc5";
const EAGAIN: i64 = 11;

// H4 packet types.
const COMMAND: u8 = 1;
const ACL: u8 = 2;
const SCO: u8 = 3;
const EVENT: u8 = 4;
const ISO: u8 = 5;

// Error codes.
const UNKNOWN_CONNECTION: u8 = 0x02;
const PAGE_TIMEOUT: u8 = 0x04;

/// 02:48:46:00:00:01, a locally administered address (sent backwards).
const ADDRESS: [u8; 6] = [0x01, 0x00, 0x00, 0x46, 0x48, 0x02];
/// LMP features: a common 4.x dual-mode controller's.
const FEATURES: [u8; 8] = [0xff, 0xff, 0x8f, 0xfe, 0xdb, 0xff, 0x5b, 0x87];
/// Supported commands, by octet of the bitmap.
const COMMANDS: &[(usize, u8)] = &[
    (0, 0xbf), (1, 0xff), (2, 0xff), (3, 0x03), (4, 0xce), (5, 0xff), (6, 0xe3), (7, 0xff), (8, 0xcf), (9, 0xff), (10, 0xe4),
    (11, 0x1f), (12, 0xf2), (13, 0x0f), (14, 0xe8), (15, 0x3e), (16, 0x38), (17, 0x77), (18, 0x8f), (19, 0xdf), (20, 0x1c),
    (24, 0x60), (25, 0xf7), (26, 0xff), (27, 0xff), (28, 0x0f), (33, 0xc0), (34, 0x01), (35, 0x08),
];

pub type Ref = Rc<RefCell<Controller>>;

pub struct Controller {
    /// Bytes from the host, up to a whole packet.
    input: Vec<u8>,
    output: VecDeque<u8>,
    name: [u8; 248],
    class: [u8; 3],
    scan_enable: u8,
    /// Simple pairing and LE, as the host turned them on (LMP host
    /// features, page 1).
    host_features: u8,
    /// An LE connection attempt is under way.
    connecting: bool,
    rng: u64,
    pub gen: u64,
}

impl Controller {
    pub fn new() -> Ref {
        let mut c = Controller {
            input: Vec::new(),
            output: VecDeque::new(),
            name: [0; 248],
            class: [0; 3],
            scan_enable: 0,
            host_features: 0,
            connecting: false,
            rng: 0x9e37_79b9_7f4a_7c15,
            gen: 0,
        };
        c.reset();
        Rc::new(RefCell::new(c))
    }

    fn reset(&mut self) {
        self.name = [0; 248];
        self.name[..10].copy_from_slice(b"HyperFluid");
        (self.class, self.scan_enable, self.host_features, self.connecting) = ([0; 3], 0, 0, false);
    }


    pub fn readable(&self) -> bool {
        !self.output.is_empty()
    }

    /// Like a raw terminal: whatever there is. (A read with nothing to
    /// read blocks, so the caller waits for [`Self::readable`].)
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, i64> {
        if self.output.is_empty() {
            return Err(EAGAIN);
        }
        let n = buf.len().min(self.output.len());
        for (b, o) in buf.iter_mut().zip(self.output.drain(..n)) {
            *b = o;
        }
        self.announce();
        Ok(n)
    }

    pub fn write(&mut self, data: &[u8]) -> usize {
        self.input.extend_from_slice(data);
        loop {
            let b = &self.input;
            let u16_at = |i: usize| b.get(i..i + 2).map(|x| u16::from_le_bytes([x[0], x[1]]) as usize);
            // The packet's length, from its header.
            let len = match b.first() {
                None => break,
                Some(&COMMAND | &SCO) => b.get(3).map(|&n| 4 + n as usize),
                Some(&ACL) => u16_at(3).map(|n| 5 + n),
                Some(&ISO) => u16_at(3).map(|n| 5 + (n & 0x3fff)),
                Some(_) => {
                    self.input.remove(0); // (not a packet: look for the next)
                    continue;
                }
            };
            let Some(len) = len.filter(|&n| n <= b.len()) else { break };
            let packet: Vec<u8> = self.input.drain(..len).collect();
            if packet[0] == COMMAND {
                self.command(u16::from_le_bytes([packet[1], packet[2]]), &packet[4..]);
            }
            // (Data packets have no connection to go to.)
        }
        self.announce();
        data.len()
    }

    fn announce(&mut self) {
        self.gen += 1;
        changed(key_of(self));
    }

    fn event(&mut self, code: u8, params: &[u8]) {
        self.output.extend([EVENT, code, params.len() as u8]);
        self.output.extend(params);
    }

    /// HCI_Command_Complete with these return parameters.
    fn complete(&mut self, op: u16, ret: &[u8]) {
        let mut p = vec![1];
        p.extend(op.to_le_bytes());
        p.extend(ret);
        self.event(0x0e, &p);
    }

    /// HCI_Command_Status: an event tells the outcome later.
    fn status(&mut self, op: u16, status: u8) {
        let o = op.to_le_bytes();
        self.event(0x0f, &[status, 1, o[0], o[1]]);
    }

    fn command(&mut self, op: u16, p: &[u8]) {
        if std::env::var_os("HF_BT").is_some() {
            eprintln!("[bt] command {op:#06x} {p:02x?}");
        }
        let arg = |i: usize| p.get(i).copied().unwrap_or(0);
        let peer: Vec<u8> = (0..6).map(arg).collect();
        // Most commands return a status and nothing else.
        let mut ret = vec![0u8];
        match op {
            // ---- link control
            0x0401 => {
                // Inquiry: nobody answers.
                self.status(op, 0);
                return self.event(0x01, &[0]);
            }
            0x0405 => {
                // Create_Connection
                self.status(op, 0);
                let mut e = vec![PAGE_TIMEOUT, 0, 0];
                e.extend(&peer);
                e.extend([1, 0]); // ACL, not encrypted
                return self.event(0x03, &e);
            }
            0x0419 => {
                // Remote_Name_Request
                self.status(op, 0);
                let mut e = vec![PAGE_TIMEOUT];
                e.extend(&peer);
                e.extend([0; 248]);
                return self.event(0x07, &e);
            }
            0x0408 | 0x041a => {
                // Create_Connection_Cancel, Remote_Name_Request_Cancel
                ret = vec![UNKNOWN_CONNECTION];
                ret.extend(&peer);
            }
            // Requests about a connection: there are none. The answers
            // to a peer's requests complete with its address.
            0x040b..=0x040e | 0x042b..=0x0430 | 0x0434 => {
                ret = vec![UNKNOWN_CONNECTION];
                ret.extend(&peer);
            }
            0x0406..=0x0418 | 0x041b..=0x042a | 0x0801..=0x0807 | 0x080b | 0x0810 => return self.status(op, UNKNOWN_CONNECTION),
            0x0809 | 0x080c | 0x080d | 0x0811 | 0x0c08 | 0x0c27 | 0x0c28 | 0x0c2d | 0x0c36 | 0x0c37 | 0x0c7b | 0x0c7c | 0x1401..=0x1408 => {
                ret = vec![UNKNOWN_CONNECTION, arg(0), arg(1)];
                ret.resize(3 + match op { 0x0809 | 0x0c2d | 0x1405 | 0x1403 | 0x1408 => 1, 0x080c | 0x0c27 | 0x0c36 | 0x0c7b | 0x1401 => 2, 0x1406 => 11, 0x1407 => 6, _ => 0 }, 0);
            }
            0x080e => ret.extend([0, 0]), // Read_Default_Link_Policy_Settings
            // ---- controller and baseband
            0x0c03 => self.reset(),
            0x0c0d => ret.extend([0; 4]), // Read_Stored_Link_Key: none
            0x0c12 => ret.extend([0; 2]), // Delete_Stored_Link_Key
            0x0c13 => {
                let n = p.len().min(248);
                self.name = [0; 248];
                self.name[..n].copy_from_slice(&p[..n]);
            }
            0x0c14 => ret.extend(self.name),
            0x0c15 | 0x0c17 => ret.extend(0x2000u16.to_le_bytes()), // accept, page timeout
            0x0c19 => ret.push(self.scan_enable),
            0x0c1a => self.scan_enable = arg(0),
            0x0c1b | 0x0c1d => ret.extend([0x00, 0x08, 0x12, 0x00]), // scan interval, window
            0x0c23 => ret.extend(self.class),
            0x0c24 => self.class = [arg(0), arg(1), arg(2)],
            0x0c25 => ret.extend([0x60, 0x00]), // CVSD
            0x0c38 => ret.push(1),
            0x0c39 => ret.extend([1, 0x33, 0x8b, 0x9e]), // the general inquiry code
            0x0c42 | 0x0c44 | 0x0c46 | 0x0c58 | 0x0c5a => ret.push(0),
            0x0c51 => ret.extend([0; 241]), // no extended inquiry response
            0x0c55 => ret.push(self.host_features & 1),
            0x0c56 => self.host_features = self.host_features & !1 | arg(0) & 1,
            0x0c57 => ret.extend([0; 32]),
            0x0c6c => ret.extend([self.host_features >> 1 & 1, 0]),
            0x0c6d => self.host_features = self.host_features & !2 | (arg(0) & 1) << 1,
            0x0c79 => ret.push(self.host_features >> 3 & 1),
            0x0c7a => self.host_features = self.host_features & !8 | (arg(0) & 1) << 3,
            // ---- informational
            // Version 4.2, revision, 4.2, manufacturer 0xffff (none), subversion
            0x1001 => ret.extend([8, 0, 0, 8, 0xff, 0xff, 0, 0]),
            0x1002 => {
                let mut map = [0u8; 64];
                for &(i, v) in COMMANDS {
                    map[i] = v;
                }
                ret.extend(map);
            }
            0x1003 => ret.extend(FEATURES),
            0x1004 => {
                ret.extend([arg(0), 2]);
                ret.extend(match arg(0) {
                    0 => FEATURES,
                    1 => [self.host_features, 0, 0, 0, 0, 0, 0, 0],
                    _ => [0; 8],
                });
            }
            // ACL length, SCO length, ACL packets, SCO packets
            0x1005 => ret.extend([0xfd, 0x03, 64, 8, 0, 8, 0]),
            0x1009 => ret.extend(ADDRESS),
            0x100b => ret.extend([1, 2, 0]), // codecs: CVSD, no vendor's
            // ---- low energy
            0x2002 => ret.extend([251, 0, 8]),
            0x2003 => ret.extend([0x21, 0, 0, 0, 0, 0, 0, 0]), // encryption, long packets
            0x2007 => ret.push(0),
            0x200d => {
                self.connecting = true;
                return self.status(op, 0);
            }
            0x200e => {
                self.complete(op, &ret);
                if std::mem::take(&mut self.connecting) {
                    // LE_Connection_Complete: unknown connection (cancelled)
                    let mut e = vec![0x01, UNKNOWN_CONNECTION];
                    e.resize(19, 0);
                    self.event(0x3e, &e);
                }
                return;
            }
            0x200f => ret.push(16),
            0x2013 | 0x2016 | 0x2019 => return self.status(op, UNKNOWN_CONNECTION),
            0x2015 => ret.extend([arg(0), arg(1), 0xff, 0xff, 0xff, 0xff, 0x1f]),
            0x2017 => {
                // LE_Encrypt(key, data), both least significant byte first
                let rev = |at: usize| std::array::from_fn(|i| arg(at + 15 - i));
                ret.extend(aes128(rev(0), rev(16)).iter().rev());
            }
            0x2018 => {
                self.rng ^= self.rng << 13;
                self.rng ^= self.rng >> 7;
                self.rng ^= self.rng << 17;
                ret.extend(self.rng.to_le_bytes());
            }
            0x201a | 0x201b | 0x2020..=0x2022 => ret = vec![UNKNOWN_CONNECTION, arg(0), arg(1)],
            0x201c => ret.extend([0xff, 0xff, 0xff, 0xff, 0xff, 0x03, 0, 0]),
            0x2023 => ret.extend([27, 0, 0x48, 0x01]),
            0x202a => ret.push(0),
            0x202f => ret.extend([251, 0, 0x48, 0x08, 251, 0, 0x48, 0x08]),
            // ---- Android's vendor commands: LE_Get_Vendor_Capabilities
            // (none of the optional features)
            0xfd53 => ret.extend([0; 8]),
            0xfc00..=0xffff => ret = vec![0x01], // unknown command
            _ => {}
        }
        self.complete(op, &ret);
    }
}

/// AES-128 of one block (a peer's address is resolved with it).
fn aes128(key: [u8; 16], data: [u8; 16]) -> [u8; 16] {
    let x2 = |a: u8| a << 1 ^ if a & 0x80 != 0 { 0x1b } else { 0 };
    // The S-box, from inverses in GF(2^8).
    let mut sbox = [0u8; 256];
    let (mut p, mut q) = (1u8, 1u8);
    loop {
        p ^= x2(p); // times 3
        q ^= q << 1;
        q ^= q << 2;
        q ^= q << 4;
        q ^= if q & 0x80 != 0 { 0x09 } else { 0 }; // divided by 3
        sbox[p as usize] = q ^ q.rotate_left(1) ^ q.rotate_left(2) ^ q.rotate_left(3) ^ q.rotate_left(4) ^ 0x63;
        if p == 1 {
            break;
        }
    }
    sbox[0] = 0x63;
    let mut k = key;
    let mut s: [u8; 16] = std::array::from_fn(|i| data[i] ^ k[i]);
    let mut rcon = 1u8;
    for round in 1..=10 {
        let t = [sbox[k[13] as usize] ^ rcon, sbox[k[14] as usize], sbox[k[15] as usize], sbox[k[12] as usize]];
        rcon = x2(rcon);
        for i in 0..16 {
            k[i] ^= if i < 4 { t[i] } else { k[i - 4] };
        }
        let r: [u8; 16] = std::array::from_fn(|i| sbox[s[(i + 4 * (i % 4)) % 16] as usize]);
        for i in 0..16 {
            let c = i / 4 * 4;
            let a = |j: usize| r[c + (i + j) % 4];
            s[i] = k[i] ^ if round == 10 { r[i] } else { x2(a(0)) ^ x2(a(1)) ^ a(1) ^ a(2) ^ a(3) };
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(c: &Ref) -> Vec<u8> {
        let mut b = vec![0; 1024];
        let n = c.borrow_mut().read(&mut b).unwrap_or(0);
        b.truncate(n);
        b
    }

    #[test]
    fn answers_setup_commands_in_h4() {
        let c = Controller::new();
        assert_eq!(c.borrow_mut().read(&mut [0; 8]), Err(EAGAIN));
        // Reset, in two pieces, with Read_BD_ADDR right behind it.
        c.borrow_mut().write(&[1, 0x03]);
        assert!(!c.borrow().readable());
        c.borrow_mut().write(&[0x0c, 0, 1, 0x09, 0x10, 0]);
        let mut want = vec![4, 0x0e, 4, 1, 0x03, 0x0c, 0, 4, 0x0e, 10, 1, 0x09, 0x10, 0];
        want.extend(ADDRESS);
        assert_eq!(read(&c), want);
        // What the host sets shows in its features page.
        c.borrow_mut().write(&[1, 0x56, 0x0c, 1, 1, 1, 0x6d, 0x0c, 2, 1, 0]);
        read(&c);
        c.borrow_mut().write(&[1, 0x04, 0x10, 1, 1]);
        assert_eq!(read(&c), [4, 0x0e, 14, 1, 0x04, 0x10, 0, 1, 2, 3, 0, 0, 0, 0, 0, 0, 0]);
        // An inquiry ends with no results; an ACL packet is swallowed.
        c.borrow_mut().write(&[2, 1, 0, 2, 0, 9, 9, 1, 0x01, 0x04, 5, 0x33, 0x8b, 0x9e, 8, 0]);
        assert_eq!(read(&c), [4, 0x0f, 4, 0, 1, 0x01, 0x04, 4, 0x01, 1, 0]);
    }

    /// FIPS 197, appendix C.1, through LE_Encrypt.
    #[test]
    fn encrypts() {
        let key: [u8; 16] = std::array::from_fn(|i| i as u8);
        let data: [u8; 16] = std::array::from_fn(|i| i as u8 * 0x11);
        let out = aes128(key, data);
        assert_eq!(out[..8], [0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30]);
        let c = Controller::new();
        let mut p = vec![1, 0x17, 0x20, 32];
        p.extend(key.iter().rev());
        p.extend(data.iter().rev());
        c.borrow_mut().write(&p);
        let r = read(&c);
        assert_eq!(r[7..23], out.iter().rev().copied().collect::<Vec<_>>()[..]);
    }
}
