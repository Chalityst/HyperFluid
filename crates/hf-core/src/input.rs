//! Input devices: a touchscreen (`/dev/input/event0`) and a keyboard
//! (`/dev/input/event1`), driven by the mouse and keys of the display
//! window.
//!
//! The window's messages arrive as [`Host`] events ([`post`]) while the
//! emulator's thread pumps them; [`deliver`] turns them into Linux input
//! events for every open descriptor, stamped with the guest's clock.
//!
//! - Left button: a finger. Wheel: a finger that drags. Right button: Back.
//!   Middle button: Home.
//! - Keys go by their position (scan codes), so Android's keyboard layout
//!   decides what they type. Escape is Back.
//!
//! `HF_INPUT=1` takes input while the window is hidden (`HF_DISPLAY=0`).

use crate::waits::{changed, key_of};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, VecDeque};
use std::rc::{Rc, Weak};

const EAGAIN: i64 = 11;
const EINVAL: i64 = 22;
const ENOENT: i64 = 2;

// Event types and codes (linux/input-event-codes.h).
const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_ABS: u16 = 3;
const EV_REP: u16 = 0x14;
const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;
const BTN_TOUCH: u16 = 0x14a;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const ABS_MT_PRESSURE: u16 = 0x3a;
const KEY_BACK: u16 = 158;
const KEY_HOMEPAGE: u16 = 172;
const INPUT_PROP_DIRECT: u16 = 1;
/// Keys the keyboard has besides 1..=88 (the main block).
const MORE_KEYS: &[u16] = &[96, 97, 98, 100, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 113, 114, 115, 117, 119, 125, 126, 127, KEY_BACK, KEY_HOMEPAGE];

/// A descriptor's queue holds this many events; then the reader has fallen
/// behind and gets SYN_DROPPED.
const QUEUE: usize = 4096;

/// What happened in the window. Positions are fractions of the display.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Host {
    Down(f32, f32),
    Move(f32, f32),
    Up,
    /// Wheel notches (up is positive), at a position.
    Wheel(f32, f32, f32),
    /// A Linux key code and whether it is down.
    Key(u16, bool),
    /// The window lost the focus: nothing stays pressed.
    Release,
    Close,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Touch,
    Keyboard,
}

pub type Ref = Rc<RefCell<Client>>;

/// An open descriptor of a device.
pub struct Client {
    kind: Kind,
    queue: VecDeque<[u8; 24]>,
    /// EVIOCSCLOCKID: CLOCK_REALTIME (the default) or a monotonic one.
    monotonic: bool,
    pub gen: u64,
}

/// What the devices report now, and the gestures under way.
#[derive(Default)]
struct State {
    keys: BTreeSet<u16>,
    /// The finger, while it touches: its position.
    finger: Option<(i32, i32)>,
    tracking: i32,
    /// A wheel's drag: how far it has yet to go (pixels), and when it last
    /// moved (host ns).
    wheel: Option<(f32, u64)>,
}

thread_local! {
    static POSTED: RefCell<VecDeque<Host>> = const { RefCell::new(VecDeque::new()) };
    static CLIENTS: RefCell<Vec<Weak<RefCell<Client>>>> = const { RefCell::new(Vec::new()) };
    static STATE: RefCell<State> = RefCell::default();
    static DUMP: Cell<bool> = const { Cell::new(false) };
    /// The window is on show (or `HF_INPUT=1`).
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
}

/// The files of `/dev/input`.
pub const FILES: [&str; 2] = ["event0", "event1"];

pub fn kind(path: &str) -> Option<Kind> {
    match path.strip_prefix("/dev/input/")? {
        "event0" => Some(Kind::Touch),
        "event1" => Some(Kind::Keyboard),
        _ => None,
    }
}

/// The display window exists; `shown`: it is on the screen.
pub fn window(shown: bool) {
    if shown || std::env::var("HF_INPUT").is_ok_and(|v| v == "1") {
        ACTIVE.with(|a| a.set(true));
    }
}

/// Is there anyone to interact with?
pub fn active() -> bool {
    ACTIVE.with(Cell::get)
}

/// Ask for a list of what every thread waits for (Ctrl+F12 in the window).
pub fn ask_dump() {
    let _ = DUMP.try_with(|d| d.set(true));
}

pub fn take_dump() -> bool {
    DUMP.with(|d| d.replace(false))
}

pub fn post(e: Host) {
    let _ = POSTED.try_with(|p| p.borrow_mut().push_back(e));
}

/// Anything to deliver, or a wheel's drag to go on with?
pub fn pending() -> bool {
    POSTED.with(|p| !p.borrow().is_empty()) || STATE.with(|s| s.borrow().wheel.is_some())
}

pub fn open(kind: Kind) -> Ref {
    let c = Rc::new(RefCell::new(Client { kind, queue: VecDeque::new(), monotonic: false, gen: 0 }));
    CLIENTS.with(|l| {
        let mut l = l.borrow_mut();
        l.retain(|w| w.strong_count() > 0);
        l.push(Rc::downgrade(&c));
    });
    c
}

/// Guest times to stamp events with: CLOCK_MONOTONIC and CLOCK_REALTIME.
#[derive(Clone, Copy)]
pub struct Now {
    pub mono: u64,
    pub real: u64,
    /// Host time, for the pace of a wheel's drag.
    pub host: u64,
}

fn emit(kind: Kind, now: Now, events: &[(u16, u16, i32)]) {
    CLIENTS.with(|l| {
        for c in l.borrow().iter().filter_map(Weak::upgrade) {
            let mut c = c.borrow_mut();
            if c.kind != kind {
                continue;
            }
            let t = if c.monotonic { now.mono } else { now.real };
            let record = |&(ty, code, value): &(u16, u16, i32)| {
                let mut b = [0u8; 24];
                b[0..8].copy_from_slice(&(t / 1_000_000_000).to_le_bytes());
                b[8..16].copy_from_slice(&(t % 1_000_000_000 / 1000).to_le_bytes());
                b[16..18].copy_from_slice(&ty.to_le_bytes());
                b[18..20].copy_from_slice(&code.to_le_bytes());
                b[20..24].copy_from_slice(&value.to_le_bytes());
                b
            };
            if c.queue.len() + events.len() > QUEUE {
                c.queue.clear();
                c.queue.push_back(record(&(EV_SYN, SYN_DROPPED, 0)));
            }
            c.queue.extend(events.iter().map(record));
            c.queue.push_back(record(&(EV_SYN, SYN_REPORT, 0)));
            c.gen += 1;
            changed(key_of(&*c));
        }
    });
}

impl State {
    fn at(x: f32, y: f32) -> (i32, i32) {
        let d = crate::device::current();
        let f = |v: f32, n: u32| ((v * n as f32) as i32).clamp(0, n as i32 - 1);
        (f(x, d.width), f(y, d.height))
    }

    fn press(&mut self, at: (i32, i32), now: Now) {
        if self.finger.is_some() {
            self.lift(now);
        }
        self.finger = Some(at);
        self.tracking = (self.tracking + 1) & 0xffff;
        emit(Kind::Touch, now, &[
            (EV_ABS, ABS_MT_SLOT, 0),
            (EV_ABS, ABS_MT_TRACKING_ID, self.tracking),
            (EV_ABS, ABS_MT_POSITION_X, at.0),
            (EV_ABS, ABS_MT_POSITION_Y, at.1),
            (EV_ABS, ABS_MT_PRESSURE, 128),
            (EV_KEY, BTN_TOUCH, 1),
        ]);
    }

    fn drag(&mut self, at: (i32, i32), now: Now) {
        if self.finger.is_some_and(|f| f != at) {
            self.finger = Some(at);
            emit(Kind::Touch, now, &[(EV_ABS, ABS_MT_POSITION_X, at.0), (EV_ABS, ABS_MT_POSITION_Y, at.1)]);
        }
    }

    fn lift(&mut self, now: Now) {
        self.wheel = None;
        if self.finger.take().is_some() {
            emit(Kind::Touch, now, &[(EV_ABS, ABS_MT_PRESSURE, 0), (EV_ABS, ABS_MT_TRACKING_ID, -1), (EV_KEY, BTN_TOUCH, 0)]);
        }
    }

    fn key(&mut self, code: u16, down: bool, now: Now) {
        let change = if down { self.keys.insert(code) } else { self.keys.remove(&code) };
        if change {
            emit(Kind::Keyboard, now, &[(EV_KEY, code, down as i32)]);
        }
    }

    /// Go on with a wheel's drag: a part of the way every few ms, and the
    /// finger lifts a moment after it arrived (at rest, so nothing flings).
    fn roll(&mut self, now: Now) {
        let (Some((left, last)), Some((x, y))) = (self.wheel, self.finger) else { return };
        let since = now.host.saturating_sub(last);
        if left.abs() < 1.0 {
            if since > 60_000_000 {
                self.lift(now);
            }
        } else if since > 8_000_000 {
            let h = crate::device::current().height as i32;
            let step = if left.abs() < 12.0 { left } else { left / 3.0 };
            let to = (y + step as i32).clamp(0, h - 1);
            self.drag((x, to), now);
            // (At the edge the rest is dropped.)
            self.wheel = Some((if to == 0 || to == h - 1 { 0.0 } else { left - step }, now.host));
        }
    }
}

/// Hand what the window posted to the devices' readers. True if the window
/// was closed.
pub fn deliver(now: Now) -> bool {
    let events: Vec<Host> = POSTED.with(|p| p.borrow_mut().drain(..).collect());
    let mut close = false;
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        for e in events {
            match e {
                Host::Down(x, y) => {
                    s.lift(now);
                    s.press(State::at(x, y), now);
                }
                Host::Move(x, y) if s.wheel.is_none() => s.drag(State::at(x, y), now),
                Host::Move(..) => {}
                Host::Up if s.wheel.is_none() => s.lift(now),
                Host::Up => {}
                Host::Wheel(n, x, y) => {
                    // (Not while the button holds the finger down.)
                    let step = n * crate::device::current().height as f32 / 9.0;
                    match s.wheel {
                        Some((left, last)) => s.wheel = Some((left + step, last)),
                        None if s.finger.is_none() => {
                            s.press(State::at(x, y), now);
                            s.wheel = Some((step, now.host));
                        }
                        None => {}
                    }
                }
                Host::Key(code, down) => s.key(code, down, now),
                Host::Release => {
                    s.lift(now);
                    for k in std::mem::take(&mut s.keys) {
                        emit(Kind::Keyboard, now, &[(EV_KEY, k, 0)]);
                    }
                }
                Host::Close => close = true,
            }
        }
        s.roll(now);
    });
    close
}

/// The Linux key code of a Windows scan code (`extended`: the keys added
/// around the original keyboard).
pub fn key_code(scan: u8, extended: bool) -> Option<u16> {
    Some(match (extended, scan) {
        (false, 1) => KEY_BACK, // Escape
        // The main block's codes are the original scan codes.
        (false, 2..=83 | 86 | 87 | 88) => scan as u16,
        (true, 0x1c) => 96,  // keypad Enter
        (true, 0x1d) => 97,  // right Ctrl
        (true, 0x35) => 98,  // keypad /
        (true, 0x38) => 100, // right Alt
        (true, 0x47) => 102, // Home
        (true, 0x48) => 103, // Up
        (true, 0x49) => 104, // Page Up
        (true, 0x4b) => 105, // Left
        (true, 0x4d) => 106, // Right
        (true, 0x4f) => 107, // End
        (true, 0x50) => 108, // Down
        (true, 0x51) => 109, // Page Down
        (true, 0x52) => 110, // Insert
        (true, 0x53) => 111, // Delete
        (true, 0x20) => 113, // mute, volume down, up
        (true, 0x2e) => 114,
        (true, 0x30) => 115,
        (true, 0x5b) => 125, // Windows keys
        (true, 0x5c) => 126,
        (true, 0x5d) => 127, // the menu key
        (true, 0x45) => 69,  // Num Lock
        _ => return None,
    })
}

pub const BACK: Host = Host::Key(KEY_BACK, true);
pub const BACK_UP: Host = Host::Key(KEY_BACK, false);
pub const HOME: Host = Host::Key(KEY_HOMEPAGE, true);
pub const HOME_UP: Host = Host::Key(KEY_HOMEPAGE, false);

fn bits(codes: impl IntoIterator<Item = u16>, max: u16) -> Vec<u8> {
    let mut b = vec![0u8; (max as usize / 64 + 1) * 8];
    for c in codes {
        b[c as usize / 8] |= 1 << (c % 8);
    }
    b
}

/// What an ioctl answers: bytes for its argument, or nothing.
pub enum Reply {
    Data(Vec<u8>),
    Done,
}

impl Client {
    pub fn readable(&self) -> bool {
        !self.queue.is_empty()
    }

    /// Whole events, as many as fit.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, i64> {
        if buf.len() < 24 {
            return Err(EINVAL);
        }
        if self.queue.is_empty() {
            return Err(EAGAIN);
        }
        let n = self.queue.len().min(buf.len() / 24);
        for (b, e) in buf.chunks_exact_mut(24).zip(self.queue.drain(..n)) {
            b.copy_from_slice(&e);
        }
        self.gen += 1;
        changed(key_of(self));
        Ok(n * 24)
    }

    fn axis(code: u16) -> Option<(i32, i32)> {
        let d = crate::device::current();
        // (max, units per mm)
        let per_mm = (d.dpi as f32 / 25.4) as i32;
        Some(match code {
            ABS_MT_SLOT => (9, 0),
            ABS_MT_POSITION_X => (d.width as i32 - 1, per_mm),
            ABS_MT_POSITION_Y => (d.height as i32 - 1, per_mm),
            ABS_MT_TRACKING_ID => (0xffff, 0),
            ABS_MT_PRESSURE => (255, 0),
            _ => return None,
        })
    }

    /// An `EVIOC*` ioctl. `arg`: what the caller passed in, for the ones
    /// that set something.
    pub fn ioctl(&mut self, cmd: u64, arg: impl Fn(u64) -> Result<Vec<u8>, i64>) -> Result<Reply, i64> {
        let (nr, size) = (cmd & 0xff, (cmd >> 16 & 0x3fff) as usize);
        let touch = self.kind == Kind::Touch;
        let axes = [ABS_MT_SLOT, ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_TRACKING_ID, ABS_MT_PRESSURE];
        let text = |s: &str| [s.as_bytes(), &[0]].concat();
        let state = |f: &dyn Fn(&State) -> Vec<u8>| STATE.with(|s| f(&s.borrow()));
        let mut data = match nr {
            0x01 => 0x01_0001i32.to_le_bytes().to_vec(), // EVIOCGVERSION
            // EVIOCGID: a virtual bus (an internal device), vendor, product, version
            0x02 => [6u16, 0x4846, if touch { 1 } else { 2 }, 1].iter().flat_map(|v| v.to_le_bytes()).collect(),
            0x03 if cmd >> 30 == 1 => return Ok(Reply::Done), // EVIOCSREP
            0x03 if !touch => [250u32, 33].iter().flat_map(|v| v.to_le_bytes()).collect(),
            // The touchscreen has the emulator's name: its settings in
            // the image (/vendor/usr/idc) make it the display's own.
            0x06 => text(if touch { "virtio_input_multi_touch_1" } else { "HyperFluid Keyboard" }),
            0x07 => text(if touch { "virtio_input_multi_touch_1/input0" } else { "hyperfluid/keyboard" }),
            0x08 => return Err(ENOENT),
            0x09 => bits(touch.then_some(INPUT_PROP_DIRECT), 31),
            0x0a => {
                // EVIOCGMTSLOTS: a code, and gets its value in each slot
                let code = u32::from_le_bytes(arg(4)?.try_into().unwrap()) as u16;
                let v = state(&|s| {
                    let v = match (code, s.finger) {
                        (ABS_MT_TRACKING_ID, None) => -1,
                        (ABS_MT_TRACKING_ID, Some(_)) => s.tracking,
                        (ABS_MT_POSITION_X, Some(f)) => f.0,
                        (ABS_MT_POSITION_Y, Some(f)) => f.1,
                        (ABS_MT_PRESSURE, Some(_)) => 128,
                        _ => 0,
                    };
                    v.to_le_bytes().to_vec()
                });
                let mut b = (code as u32).to_le_bytes().to_vec();
                b.extend(v);
                for _ in 1..10 {
                    b.extend(if code == ABS_MT_TRACKING_ID { -1i32 } else { 0 }.to_le_bytes());
                }
                b
            }
            0x18 => state(&|s| if touch { bits(s.finger.map(|_| BTN_TOUCH), 0x2ff) } else { bits(s.keys.iter().copied(), 0x2ff) }),
            0x19..=0x1b => vec![0; 8], // LEDs, sounds, switches: none on
            0x20 => bits(if touch { vec![EV_SYN, EV_KEY, EV_ABS] } else { vec![EV_SYN, EV_KEY, EV_REP] }, 0x1f),
            0x21 if touch => bits([BTN_TOUCH], 0x2ff),
            0x21 => bits((1..=88).filter(|k| *k != 84 && *k != 85).chain(MORE_KEYS.iter().copied()), 0x2ff),
            0x23 if touch => bits(axes, 0x3f),
            0x22..=0x3f => vec![0; size.min(96)], // no codes of the other types
            0x40..=0x7f => {
                // EVIOCGABS: value, minimum, maximum, fuzz, flat, resolution
                let (max, res) = if touch { Self::axis((nr - 0x40) as u16) } else { None }.ok_or(EINVAL)?;
                [0, 0, max, 0, 0, res].iter().flat_map(|v: &i32| v.to_le_bytes()).collect()
            }
            0x90 | 0x91 => return Ok(Reply::Done), // EVIOCGRAB, EVIOCREVOKE
            0xa0 => {
                self.monotonic = match u32::from_le_bytes(arg(4)?.try_into().unwrap()) {
                    0 => false,
                    1 | 7 => true,
                    _ => return Err(EINVAL),
                };
                return Ok(Reply::Done);
            }
            _ => return Err(EINVAL),
        };
        data.truncate(size);
        Ok(Reply::Data(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(c: &Ref) -> Vec<(u16, u16, i32)> {
        let mut b = vec![0; 24 * 64];
        let n = c.borrow_mut().read(&mut b).unwrap_or(0);
        b[..n].chunks(24).map(|e| (u16::from_le_bytes([e[16], e[17]]), u16::from_le_bytes([e[18], e[19]]), i32::from_le_bytes(e[20..24].try_into().unwrap()))).collect()
    }

    fn query(c: &Ref, nr: u64, size: u64) -> Vec<u8> {
        match c.borrow_mut().ioctl(2 << 30 | size << 16 | 0x45 << 8 | nr, |_| Err(EINVAL)) {
            Ok(Reply::Data(d)) => d,
            _ => panic!("ioctl {nr:#x}"),
        }
    }

    const NOW: Now = Now { mono: 5_000_001_000, real: 9_000_002_000, host: 0 };

    #[test]
    fn a_click_is_a_finger() {
        let (t, k) = (open(kind("/dev/input/event0").unwrap()), open(kind("/dev/input/event1").unwrap()));
        assert!(kind("/dev/input/event2").is_none());
        let d = crate::device::current();
        let (w, h) = (d.width as i32, d.height as i32);
        for e in [Host::Move(0.1, 0.1), Host::Down(0.5, 0.25), Host::Move(1.5, 0.25), Host::Up] {
            post(e);
        }
        assert!(pending() && !deliver(NOW) && !pending());
        let syn = (EV_SYN, SYN_REPORT, 0);
        let got = events(&t);
        assert_eq!(got[2..7], [(EV_ABS, ABS_MT_POSITION_X, w / 2), (EV_ABS, ABS_MT_POSITION_Y, h / 4), (EV_ABS, ABS_MT_PRESSURE, 128), (EV_KEY, BTN_TOUCH, 1), syn]);
        assert_eq!(got[7..], [(EV_ABS, ABS_MT_POSITION_X, w - 1), (EV_ABS, ABS_MT_POSITION_Y, h / 4), syn, (EV_ABS, ABS_MT_PRESSURE, 0), (EV_ABS, ABS_MT_TRACKING_ID, -1), (EV_KEY, BTN_TOUCH, 0), syn]);
        assert!(events(&k).is_empty() && !t.borrow().readable());
        post(Host::Close);
        assert!(deliver(NOW));
    }

    #[test]
    fn keys_repeat_only_as_android_decides_and_are_let_go() {
        let k = open(Kind::Keyboard);
        k.borrow_mut().ioctl(1 << 30 | 4 << 16 | 0x45a0, |_| Ok(vec![1, 0, 0, 0])).ok().unwrap();
        let a = key_code(0x1e, false).unwrap();
        for e in [Host::Key(a, true), Host::Key(a, true), Host::Release, Host::Key(a, false)] {
            post(e);
        }
        deliver(NOW);
        let mut b = [0u8; 24];
        assert_eq!(k.borrow_mut().read(&mut b), Ok(24));
        assert_eq!((b[0], b[8]), (5, 1), "the monotonic clock, in s and us");
        let syn = (EV_SYN, SYN_REPORT, 0);
        assert_eq!(events(&k), [syn, (EV_KEY, 30, 0), syn]);
        assert_eq!((key_code(1, false), key_code(0x48, true), key_code(0x48, false)), (Some(KEY_BACK), Some(103), Some(72)));
    }

    #[test]
    fn the_wheel_drags_and_comes_to_rest() {
        let t = open(Kind::Touch);
        post(Host::Wheel(-1.0, 0.5, 0.5));
        let mut now = NOW;
        let mut all = Vec::new();
        for _ in 0..60 {
            deliver(now);
            now.host += 10_000_000;
            all.extend(events(&t));
        }
        assert!(!pending(), "it ends by itself");
        let ys: Vec<i32> = all.iter().filter(|e| e.1 == ABS_MT_POSITION_Y).map(|e| e.2).collect();
        let h = crate::device::current().height as i32;
        assert_eq!(ys[0], h / 2);
        assert!(ys.windows(2).all(|w| w[1] < w[0]) && (h / 2 - ys.last().unwrap() - h / 9).abs() <= 6, "{ys:?}");
        assert_eq!(all[all.len() - 2], (EV_KEY, BTN_TOUCH, 0));
    }

    /// What Android's EventHub asks to tell a touchscreen and a keyboard.
    #[test]
    fn describes_itself() {
        let (t, k) = (open(Kind::Touch), open(Kind::Keyboard));
        let has = |b: &[u8], c: u16| b[c as usize / 8] >> (c % 8) & 1 == 1;
        assert!(has(&query(&t, 0x09, 4), INPUT_PROP_DIRECT) && !has(&query(&k, 0x09, 4), INPUT_PROP_DIRECT));
        let abs = query(&t, 0x23, 8);
        assert!(has(&abs, ABS_MT_POSITION_X) && has(&abs, ABS_MT_POSITION_Y) && has(&abs, ABS_MT_SLOT));
        let x = query(&t, 0x40 + ABS_MT_POSITION_X as u64, 24);
        assert_eq!(i32::from_le_bytes(x[8..12].try_into().unwrap()), crate::device::current().width as i32 - 1);
        let keys = query(&k, 0x21, 96);
        assert!([16, 21, 30, 57, 28, 103, KEY_BACK, KEY_HOMEPAGE].iter().all(|&c| has(&keys, c)), "Q, Y, A, space, enter, ...");
        assert!(!has(&keys, BTN_TOUCH) && query(&k, 0x23, 8) == [0; 8]);
        assert_eq!(query(&t, 0x06, 256), b"virtio_input_multi_touch_1\0");
    }
}
