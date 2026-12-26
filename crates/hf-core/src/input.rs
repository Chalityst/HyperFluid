//! Input devices: a touchscreen (`/dev/input/event0`), a keyboard
//! (`/dev/input/event1`) and, in desktop mode, a mouse
//! (`/dev/input/event2`), driven by the mouse and keys of the display
//! window.
//!
//! The window's messages arrive as [`Host`] events ([`post`]) while the
//! emulator's thread pumps them; [`deliver`] turns them into Linux input
//! events for every open descriptor, stamped with the guest's clock.
//!
//! - Left button: a finger. Wheel: a finger that drags. Right button: Back.
//!   Middle button: Home.
//!   (In desktop mode they are a mouse's instead: see [`Mouse`].)
//! - Keys go by their position (scan codes), so Android's keyboard layout
//!   decides what they type. Escape is Back.
//!
//! `HF_INPUT=1` takes input while the window is hidden (`HF_DISPLAY=0`).
//! `HF_CURSOR=0` hides the host's cursor over the window in desktop mode
//! (it stays by default: Android's own pointer isn't drawn yet).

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
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const EV_REP: u16 = 0x14;
const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;
const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const REL_HWHEEL: u16 = 6;
const REL_WHEEL: u16 = 8;
const REL_WHEEL_HI_RES: u16 = 0x0b;
const REL_HWHEEL_HI_RES: u16 = 0x0c;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
/// The thumb buttons: Android makes them Back and Forward.
pub const BTN_SIDE: u16 = 0x113;
pub const BTN_EXTRA: u16 = 0x114;
const BTN_TOUCH: u16 = 0x14a;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const ABS_MT_PRESSURE: u16 = 0x3a;
pub const KEY_BACK: u16 = 158;
pub const KEY_ESC: u16 = 1;
pub const KEY_HOMEPAGE: u16 = 172;
/// The apps used last (Android's APP_SWITCH).
pub const KEY_APPSELECT: u16 = 580;
const INPUT_PROP_POINTER: u16 = 0;
const INPUT_PROP_DIRECT: u16 = 1;
/// Keys the keyboard has besides 1..=88 (the main block).
const MORE_KEYS: &[u16] = &[96, 97, 98, 100, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 113, 114, 115, 117, 119, 125, 126, 127, KEY_BACK, KEY_HOMEPAGE, KEY_APPSELECT];

/// A descriptor's queue holds this many events; then the reader has fallen
/// behind and gets SYN_DROPPED.
const QUEUE: usize = 4096;

/// Pixel `at` of a window `of` this many pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spot {
    pub at: [i32; 2],
    pub of: [i32; 2],
}

/// What happened in the window. Positions are fractions of the display.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Host {
    Down(f32, f32),
    Move(f32, f32),
    Up,
    /// Finger 1 to 9 (a key's: see [`crate::keymap`]) is here, or lifts.
    Touch(u8, Option<(f32, f32)>),
    /// Wheel notches (up is positive), at a position.
    Wheel(f32, f32, f32),
    /// Desktop mode: the mouse is here,
    MouseMove(Spot),
    /// one of its buttons (`BTN_*`) went down or up,
    Button(u16, bool, Spot),
    /// its wheel turned (right and up are positive; 120 to a notch),
    Scroll(i32, i32, Spot),
    /// it left the window,
    MouseLeave,
    /// or the window lost hold of it: no button stays pressed.
    MouseLost,
    /// A Linux key code and whether it is down.
    Key(u16, bool),
    /// The mouse itself, wherever its cursor is: steps, a button, the wheel.
    Steps(i32, i32),
    Press(u16, bool),
    Turn(i32),
    /// The window lost the focus: nothing stays pressed.
    Release,
    Close,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Touch,
    Keyboard,
    Mouse,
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
    /// The fingers that touch: position and number. The first is the mouse's.
    fingers: [Option<((i32, i32), i32)>; 10],
    tracking: i32,
    /// Whose events come now.
    slot: usize,
    /// What the keys' fingers have yet to do, and from when on they may.
    todo: [(VecDeque<Option<(f32, f32)>>, u64); 10],
    /// A wheel's drag: how far it has yet to go (pixels), and when it last
    /// moved (host ns).
    wheel: Option<(f32, u64)>,
    mouse: Mouse,
}

/// The desktop's mouse: a plain relative one (`BTN_MOUSE`, `REL_X`,
/// `REL_Y`), since that is all Android 14's EventHub classes as a cursor.
/// Absolute axes need `BTN_TOUCH` to count at all, and then make a
/// touchscreen (no pointer, no wheel, not `SOURCE_MOUSE`), a pen, or a
/// touchpad, which is relative again.
///
/// Android's pointer still stands exactly where the host's does:
///
/// - No acceleration. Android scales motion by its speed over the events'
///   own times. An event at the same time as the last replaces it, and one
///   more than 40 ms after it starts afresh; either way one sample is left,
///   which has no speed, and the scale is 1. So events keep the time of the
///   first for [`HOLD`].
///   Later Android versions scale by a curve, whose lowest step isn't 1:
///   see [`set_gain`]. Motion is whole steps, so there the pointer can be
///   up to half a step off, which the next motion takes into account.
/// - No drift. The pointer stops at the display's edges, so a push far past
///   a corner puts it in a known place. That happens whenever its place is
///   not known (`at` is `None`), as on entering the window, and motion that
///   ends at an edge is a push past that edge. (Not at the top: Android 17
///   opens its notifications for that, which takes the next click.)
///
/// A real Linux kernel gives events its own times (see [`paced`]). There,
/// motion really waits until Android takes the pointer as stopped, and what
/// comes after it waits too; of several motions in a row the last counts.
/// (The host's cursor, which is the one to be seen, doesn't wait.) Where
/// Android moves its pointer evenly, none of this is needed: see
/// [`set_gain`].
#[derive(Default)]
struct Mouse {
    /// What waits, and when Android last got motion (host ns).
    later: VecDeque<Host>,
    moved: Option<u64>,
    /// Where Android's pointer is.
    at: Option<(f64, f64)>,
    buttons: BTreeSet<u16>,
    /// The time events have now.
    stamp: Option<Now>,
    /// Parts of a notch not yet reported, across and up.
    wheel: [i32; 2],
}

/// How long a key's finger rests where it came down: two frames.
const REST: u64 = 33_000_000;
/// Longer than the 40 ms after which Android takes a pointer as stopped.
const HOLD: u64 = 41_000_000;
/// The same with room for some delay on the way.
const PACE: u64 = 45_000_000;
/// Often enough for any screen, where nothing has to stop first.
const EVEN_PACE: u64 = 4_000_000;

thread_local! {
    static POSTED: RefCell<VecDeque<Host>> = const { RefCell::new(VecDeque::new()) };
    static CLIENTS: RefCell<Vec<Weak<RefCell<Client>>>> = const { RefCell::new(Vec::new()) };
    static STATE: RefCell<State> = RefCell::default();
    static DUMP: Cell<bool> = const { Cell::new(false) };
    static GAIN: Cell<f64> = const { Cell::new(1.0) };
    static PACED: Cell<bool> = const { Cell::new(false) };
    /// Android's pointer goes equally far for every step.
    static EVEN: Cell<bool> = const { Cell::new(false) };
    /// The window is on show (or `HF_INPUT=1`).
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    /// Android has read the mouse's events, so it draws a pointer.
    static POINTER: Cell<bool> = const { Cell::new(false) };
}

/// Is this a desktop, with a mouse (`HF_MODE=desktop`)?
pub fn desktop() -> bool {
    static D: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *D.get_or_init(|| std::env::var("HF_MODE").is_ok_and(|v| v == "desktop"))
}

/// Does Android's pointer take the place of the host's cursor?
pub fn hides_cursor() -> bool {
    desktop() && POINTER.with(Cell::get) && std::env::var("HF_CURSOR").is_ok_and(|v| v == "0")
}

/// How far Android `sdk` moves its pointer for one step of the mouse,
/// standing still before, with the pointer speed setting in the middle.
/// (After 14: the first segment of its acceleration curve, by the setting,
/// and by the display's density. From 17 on the acceleration can be switched
/// off, which HyperFluid's home screen does: then every step is that of
/// libinput's `createFlatAccelerationCurve`, however fast.)
pub fn set_gain(sdk: Option<u32>) {
    let dpi = crate::device::current().dpi as f64 / 320.0;
    let sdk = sdk.unwrap_or(0);
    EVEN.with(|e| e.set(sdk >= 37));
    GAIN.with(|g| {
        g.set(match sdk {
            37.. => 2.25 * dpi,
            35.. => 3.19 * 0.64 * dpi,
            _ => 1.0,
        })
    });
}

/// See [`set_gain`].
pub fn gain() -> f64 {
    GAIN.with(Cell::get)
}

/// Events' times will be the guest's own.
pub fn paced() {
    PACED.with(|p| p.set(true));
}

/// The files of `/dev/input`.
pub fn files() -> &'static [&'static str] {
    files_of(desktop())
}

fn files_of(desktop: bool) -> &'static [&'static str] {
    if desktop { &["event0", "event1", "event2"] } else { &["event0", "event1"] }
}

pub fn kind(path: &str) -> Option<Kind> {
    kind_of(path, desktop())
}

fn kind_of(path: &str, desktop: bool) -> Option<Kind> {
    let i = files_of(desktop).iter().position(|f| path.strip_prefix("/dev/input/") == Some(f))?;
    Some([Kind::Touch, Kind::Keyboard, Kind::Mouse][i])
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

/// How the phone is held: upright, or on its left side (1).
static TURNED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static SHAKEN: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

pub fn turned() -> u8 {
    TURNED.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn turn() {
    TURNED.fetch_xor(1, std::sync::atomic::Ordering::Relaxed);
}

/// Shake the phone for a moment.
pub fn shake() {
    *SHAKEN.lock().unwrap() = Some(std::time::Instant::now());
}

pub fn shaking() -> bool {
    SHAKEN.lock().unwrap().is_some()
}

/// What the phone's motion sensor feels, in m/s2 (to the right, up along
/// the screen, and out of it): the ground's push, and shaking.
pub fn acceleration() -> [f32; 3] {
    let mut a = if turned() == 0 { [0.0, 9.77, 0.81] } else { [9.77, 0.0, 0.81] };
    let mut s = SHAKEN.lock().unwrap();
    match s.map(|t| t.elapsed().as_secs_f32()) {
        Some(t) if t < 1.0 => {
            // Four times a second there and back.
            let k = (t * 4.0 * std::f32::consts::TAU).sin();
            a[0] += 28.0 * k;
            a[1] += 12.0 * k;
        }
        Some(_) => *s = None,
        None => {}
    }
    a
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

/// Anything to deliver, or something that waited to go on with?
pub fn pending() -> bool {
    POSTED.with(|p| !p.borrow().is_empty()) || STATE.with(|s| s.borrow().wheel.is_some() || !s.borrow().mouse.later.is_empty() || s.borrow().todo.iter().any(|t| !t.0.is_empty()))
}

pub fn open(kind: Kind) -> Ref {
    let c = Rc::new(RefCell::new(Client { kind, queue: VecDeque::new(), monotonic: false, gen: 0 }));
    CLIENTS.with(|l| {
        let mut l = l.borrow_mut();
        l.retain(|w| w.strong_count() > 0);
        l.push(Rc::downgrade(&c));
    });
    if kind == Kind::Mouse {
        STATE.with(|s| s.borrow_mut().mouse.at = None); // (what came before is lost on it)
    }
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

/// Give events to a device's readers. False if one had fallen behind and
/// lost some.
fn emit(kind: Kind, now: Now, events: &[(u16, u16, i32)]) -> bool {
    let mut kept = true;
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
                kept = false;
                c.queue.clear();
                c.queue.push_back(record(&(EV_SYN, SYN_DROPPED, 0)));
            }
            c.queue.extend(events.iter().map(record));
            c.queue.push_back(record(&(EV_SYN, SYN_REPORT, 0)));
            c.gen += 1;
            changed(key_of(&*c));
        }
    });
    kept
}

impl Spot {
    /// The display's pixel here: the one under the middle of the window's,
    /// and the window's edges are the display's.
    fn pixel(self) -> (i32, i32) {
        let d = crate::device::current();
        let f = |i: i32, of: i32, n: u32| match i {
            i if i <= 0 => 0,
            i if i >= of - 1 => n as i32 - 1,
            i => ((2 * i as i64 + 1) * n as i64 / (2 * of as i64)) as i32,
        };
        (f(self.at[0], self.of[0], d.width), f(self.at[1], self.of[1], d.height))
    }
}

impl Mouse {
    /// (After a loss Android's pointer may be anywhere.)
    fn emit(&mut self, now: Now, events: &[(u16, u16, i32)]) {
        let t = match self.stamp {
            Some(t) if now.mono < t.mono + HOLD => t,
            _ => now,
        };
        self.stamp = Some(t);
        if !emit(Kind::Mouse, t, events) {
            self.at = None;
        }
    }

    /// Give Android what has waited long enough.
    fn catch_up(&mut self, now: Now) {
        while let Some(&e) = self.later.front() {
            let done = match e {
                Host::MouseMove(p) | Host::Button(_, _, p) | Host::Scroll(_, _, p) => self.go(p.pixel(), now),
                Host::MouseLeave => self.leave(now),
                Host::Steps(x, y) => self.step(x, y, now),
                _ => true,
            };
            if !done {
                return;
            }
            self.later.pop_front();
            match e {
                Host::Button(code, down, _) => self.button(code, down, now),
                Host::Scroll(x, y, _) => self.scroll([x, y], now),
                Host::Press(code, down) => self.button(code, down, now),
                Host::Turn(n) => self.scroll([0, n], now),
                Host::MouseLost => self.let_go(now),
                _ => {}
            }
        }
    }

    /// May Android get motion now?
    fn may_move(&mut self, now: Now) -> bool {
        let pace = if EVEN.with(Cell::get) { EVEN_PACE } else { PACE };
        if PACED.with(Cell::get) && self.moved.is_some_and(|t| now.host < t + pace) {
            return false;
        }
        self.moved = Some(now.host);
        true
    }

    /// Steps as they come. (Where Android's pointer is then, nobody knows.)
    fn step(&mut self, x: i32, y: i32, now: Now) -> bool {
        let moves: Vec<_> = [(EV_REL, REL_X, x), (EV_REL, REL_Y, y)].into_iter().filter(|m| m.2 != 0).collect();
        if !moves.is_empty() {
            if !self.may_move(now) {
                return false;
            }
            self.at = None;
            self.emit(now, &moves);
        }
        true
    }

    /// Move there. False if that has to wait.
    fn go(&mut self, to: (i32, i32), now: Now) -> bool {
        let d = crate::device::current();
        let gain = GAIN.with(Cell::get);
        // Steps that go at least this many pixels.
        let over = |n: i32| (n as f64 / gain).ceil() as i32;
        let (w, h) = (d.width as i32, d.height as i32);
        let from = match self.at {
            Some(at) => at,
            None => {
                if !self.may_move(now) {
                    return false;
                }
                // (Not the top: Android opens its notifications for that.)
                let corner = (0.0, h as f64 - 1.0);
                self.at = Some(corner);
                self.emit(now, &[(EV_REL, REL_X, -2 * over(w)), (EV_REL, REL_Y, 2 * over(h))]);
                corner
            }
        };
        let known = self.at.is_some();
        let even = EVEN.with(Cell::get);
        // The steps to take, and where they end.
        let by = |from: f64, to: i32, n: i32| match to {
            _ if from == to as f64 => (0, from),
            0 if n == h && even => (-((from / gain).ceil() as i32), 0.0),
            0 => (-over(n), 0.0),
            to if to == n - 1 => (over(n), to as f64),
            to => {
                let steps = ((to as f64 - from) / gain).round();
                (steps as i32, from + steps * gain)
            }
        };
        let (x, y) = (by(from.0, to.0, w), by(from.1, to.1, h));
        let moves = [(EV_REL, REL_X, x.0), (EV_REL, REL_Y, y.0)];
        let moves: Vec<_> = moves.into_iter().filter(|m| m.2 != 0).collect();
        if !moves.is_empty() && !self.may_move(now) {
            return false;
        }
        self.at = known.then_some((x.1, y.1));
        if !moves.is_empty() {
            self.emit(now, &moves);
        }
        true
    }

    fn button(&mut self, code: u16, down: bool, now: Now) {
        let change = if down { self.buttons.insert(code) } else { self.buttons.remove(&code) };
        if change {
            self.emit(now, &[(EV_KEY, code, down as i32)]);
        }
    }

    fn let_go(&mut self, now: Now) {
        while let Some(&b) = self.buttons.first() {
            self.button(b, false, now);
        }
    }

    /// The wheel, as Linux reports a fine one: every part of a notch
    /// (`_HI_RES`), and the notches as they fill up. (Android 14 reads only
    /// whole notches.)
    fn scroll(&mut self, by: [i32; 2], now: Now) {
        let mut events = Vec::new();
        for (i, (notch, fine)) in [(REL_HWHEEL, REL_HWHEEL_HI_RES), (REL_WHEEL, REL_WHEEL_HI_RES)].into_iter().enumerate() {
            let (by, sum) = (by[i], &mut self.wheel[i]);
            if by == 0 {
                continue;
            }
            if *sum != 0 && (*sum > 0) != (by > 0) {
                *sum = 0; // it turned back
            }
            *sum += by;
            events.push((EV_REL, fine, by));
            if *sum / 120 != 0 {
                events.push((EV_REL, notch, *sum / 120));
                *sum %= 120;
            }
        }
        if !events.is_empty() {
            self.emit(now, &events);
        }
    }

    /// The host's cursor left. A mouse has no event for that; Android's
    /// pointer goes to the right edge, which takes it out of sight and off
    /// what it hovered over. False if that has to wait.
    fn leave(&mut self, now: Now) -> bool {
        self.wheel = [0; 2];
        if let (Some((_, y)), true) = (self.at, self.buttons.is_empty()) {
            // (Not onto the bars at the top and bottom, which do things.)
            let d = crate::device::current();
            let bar = (d.dpi * 56 / 160) as i32;
            let y = (y.round() as i32).min(d.height as i32 - bar).max(bar);
            if !self.go((d.width as i32 - 1, y), now) {
                return false;
            }
            if !EVEN.with(Cell::get) {
                self.at = None;
            }
        }
        true
    }
}

impl State {
    fn at(x: f32, y: f32) -> (i32, i32) {
        let d = crate::device::current();
        // (Android wants places on the upright display.)
        let (x, y) = if turned() == 0 { (x, y) } else { (1.0 - y, x) };
        let f = |v: f32, n: u32| ((v * n as f32) as i32).clamp(0, n as i32 - 1);
        (f(x, d.width), f(y, d.height))
    }

    /// Events of finger `i`, after a word that they are its.
    fn finger(&mut self, i: usize, now: Now, events: &[(u16, u16, i32)]) {
        let mut all = Vec::with_capacity(8);
        if self.slot != i {
            self.slot = i;
            all.push((EV_ABS, ABS_MT_SLOT, i as i32));
        }
        all.extend_from_slice(events);
        emit(Kind::Touch, now, &all);
    }

    fn press(&mut self, i: usize, at: (i32, i32), now: Now) {
        if self.fingers[i].is_some() {
            self.lift(i, now);
        }
        let first = self.fingers.iter().all(Option::is_none);
        self.tracking = (self.tracking + 1) & 0xffff;
        self.fingers[i] = Some((at, self.tracking));
        self.slot = i;
        let mut events = vec![
            (EV_ABS, ABS_MT_SLOT, i as i32),
            (EV_ABS, ABS_MT_TRACKING_ID, self.tracking),
            (EV_ABS, ABS_MT_POSITION_X, at.0),
            (EV_ABS, ABS_MT_POSITION_Y, at.1),
            (EV_ABS, ABS_MT_PRESSURE, 128),
        ];
        if first {
            events.push((EV_KEY, BTN_TOUCH, 1));
        }
        emit(Kind::Touch, now, &events);
    }

    /// Let a key's finger do what it can now. It rests for a moment where it
    /// came down, as one of flesh does: apps take what happens at once for
    /// one thing.
    fn go_on(&mut self, i: usize, now: Now) {
        while now.host >= self.todo[i].1 {
            let Some(next) = self.todo[i].0.pop_front() else { return };
            match next {
                None => {
                    self.lift(i, now);
                    self.todo[i].1 = now.host + REST / 2;
                }
                Some((x, y)) if self.fingers[i].is_some() => self.drag(i, State::at(x, y), now),
                Some((x, y)) => {
                    self.press(i, State::at(x, y), now);
                    self.todo[i].1 = now.host + REST;
                }
            }
        }
    }

    fn drag(&mut self, i: usize, at: (i32, i32), now: Now) {
        if let Some(f) = self.fingers[i].as_mut().filter(|f| f.0 != at) {
            f.0 = at;
            self.finger(i, now, &[(EV_ABS, ABS_MT_POSITION_X, at.0), (EV_ABS, ABS_MT_POSITION_Y, at.1)]);
        }
    }

    fn lift(&mut self, i: usize, now: Now) {
        if i == 0 {
            self.wheel = None;
        }
        if self.fingers[i].take().is_some() {
            let mut events = vec![(EV_ABS, ABS_MT_PRESSURE, 0), (EV_ABS, ABS_MT_TRACKING_ID, -1)];
            if self.fingers.iter().all(Option::is_none) {
                events.push((EV_KEY, BTN_TOUCH, 0));
            }
            self.finger(i, now, &events);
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
        let (Some((left, last)), Some(((x, y), _))) = (self.wheel, self.fingers[0]) else { return };
        let since = now.host.saturating_sub(last);
        if left.abs() < 1.0 {
            if since > 60_000_000 {
                self.lift(0, now);
            }
        } else if since > 8_000_000 {
            let d = crate::device::current();
            let step = if left.abs() < 12.0 { left } else { left / 3.0 };
            // (On its side, down in the window is to the display's left.)
            let (to, edge) = if turned() == 0 {
                let to = (y + step as i32).clamp(0, d.height as i32 - 1);
                ((x, to), to == 0 || to == d.height as i32 - 1)
            } else {
                let to = (x - step as i32).clamp(0, d.width as i32 - 1);
                ((to, y), to == 0 || to == d.width as i32 - 1)
            };
            self.drag(0, to, now);
            // (At the edge the rest is dropped.)
            self.wheel = Some((if edge { 0.0 } else { left - step }, now.host));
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
                    s.lift(0, now);
                    s.press(0, State::at(x, y), now);
                }
                Host::Move(x, y) if s.wheel.is_none() => s.drag(0, State::at(x, y), now),
                Host::Move(..) => {}
                Host::Up if s.wheel.is_none() => s.lift(0, now),
                Host::Up => {}
                Host::Touch(i, at) => {
                    let i = (i as usize).clamp(1, 9);
                    let down = s.fingers[i].is_some();
                    let q = &mut s.todo[i].0;
                    // (Of several moves in a row the last counts.)
                    let moves = q.back().is_some_and(Option::is_some) && if q.len() > 1 { q[q.len() - 2].is_some() } else { down };
                    if moves && at.is_some() {
                        q.pop_back();
                    }
                    q.push_back(at);
                    s.go_on(i, now);
                }
                Host::Wheel(n, x, y) => {
                    // (Not while the button holds the finger down.)
                    let d = crate::device::current();
                    let step = n * if turned() == 0 { d.height as f32 / 9.0 } else { d.width as f32 / 5.0 };
                    match s.wheel {
                        Some((left, last)) => s.wheel = Some((left + step, last)),
                        None if s.fingers[0].is_none() => {
                            s.press(0, State::at(x, y), now);
                            s.wheel = Some((step, now.host));
                        }
                        None => {}
                    }
                }
                Host::MouseMove(_) | Host::Button(..) | Host::Scroll(..) | Host::MouseLeave | Host::MouseLost | Host::Steps(..) | Host::Press(..) | Host::Turn(_) => {
                    let mut e = e;
                    if let (Host::Steps(x, y), Some(&Host::Steps(a, b))) = (e, s.mouse.later.back()) {
                        s.mouse.later.pop_back();
                        e = Host::Steps(x + a, y + b);
                    }
                    if let (Host::MouseMove(_), Some(Host::MouseMove(_))) = (e, s.mouse.later.back()) {
                        s.mouse.later.pop_back();
                    }
                    s.mouse.later.push_back(e);
                    if !PACED.with(Cell::get) {
                        s.mouse.catch_up(now);
                    }
                }
                Host::Key(code, down) => s.key(code, down, now),
                Host::Release => {
                    for i in 0..10 {
                        s.todo[i].0.clear();
                        s.lift(i, now);
                    }
                    s.mouse.later.push_back(Host::MouseLost);
                    s.mouse.catch_up(now);
                    for k in std::mem::take(&mut s.keys) {
                        emit(Kind::Keyboard, now, &[(EV_KEY, k, 0)]);
                    }
                }
                Host::Close => close = true,
            }
        }
        s.mouse.catch_up(now);
        (1..10).for_each(|i| s.go_on(i, now));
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
        if self.kind == Kind::Mouse {
            POINTER.with(|p| p.set(true));
        }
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
        let (touch, mouse) = (self.kind == Kind::Touch, self.kind == Kind::Mouse);
        let axes = [ABS_MT_SLOT, ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_TRACKING_ID, ABS_MT_PRESSURE];
        let text = |s: &str| [s.as_bytes(), &[0]].concat();
        let state = |f: &dyn Fn(&State) -> Vec<u8>| STATE.with(|s| f(&s.borrow()));
        let mut data = match nr {
            0x01 => 0x01_0001i32.to_le_bytes().to_vec(), // EVIOCGVERSION
            // EVIOCGID: a virtual bus (an internal device), vendor, product, version
            0x02 => [6u16, 0x4846, match self.kind { Kind::Touch => 1, Kind::Keyboard => 2, Kind::Mouse => 3 }, 1].iter().flat_map(|v| v.to_le_bytes()).collect(),
            0x03 if cmd >> 30 == 1 => return Ok(Reply::Done), // EVIOCSREP
            0x03 if self.kind == Kind::Keyboard => [250u32, 33].iter().flat_map(|v| v.to_le_bytes()).collect(),
            // The touchscreen has the emulator's name: its settings in
            // the image (/vendor/usr/idc) make it the display's own.
            0x06 => text(match self.kind {
                Kind::Touch => "virtio_input_multi_touch_1",
                Kind::Keyboard => "HyperFluid Keyboard",
                Kind::Mouse => "HyperFluid Mouse",
            }),
            0x07 => text(match self.kind {
                Kind::Touch => "virtio_input_multi_touch_1/input0",
                Kind::Keyboard => "hyperfluid/keyboard",
                Kind::Mouse => "hyperfluid/mouse",
            }),
            0x08 => return Err(ENOENT),
            0x09 => bits(touch.then_some(INPUT_PROP_DIRECT).or(mouse.then_some(INPUT_PROP_POINTER)), 31),
            0x0a if mouse => return Err(EINVAL),
            0x0a => {
                // EVIOCGMTSLOTS: a code, and gets its value in each slot
                let code = u32::from_le_bytes(arg(4)?.try_into().unwrap()) as u16;
                let v = state(&|s| {
                    s.fingers.iter().flat_map(|f| match (code, f) {
                        (ABS_MT_TRACKING_ID, None) => -1,
                        (ABS_MT_TRACKING_ID, Some(f)) => f.1,
                        (ABS_MT_POSITION_X, Some(f)) => f.0.0,
                        (ABS_MT_POSITION_Y, Some(f)) => f.0.1,
                        (ABS_MT_PRESSURE, Some(_)) => 128,
                        _ => 0i32,
                    }.to_le_bytes()).collect()
                });
                let mut b = (code as u32).to_le_bytes().to_vec();
                b.extend(v);
                b
            }
            0x18 => state(&|s| match self.kind {
                Kind::Touch => bits(s.fingers.iter().any(Option::is_some).then_some(BTN_TOUCH), 0x2ff),
                Kind::Keyboard => bits(s.keys.iter().copied(), 0x2ff),
                Kind::Mouse => bits(s.mouse.buttons.iter().copied(), 0x2ff),
            }),
            0x19..=0x1b => vec![0; 8], // LEDs, sounds, switches: none on
            0x20 => bits([EV_SYN, EV_KEY, match self.kind {
                Kind::Touch => EV_ABS,
                Kind::Keyboard => EV_REP,
                Kind::Mouse => EV_REL,
            }], 0x1f),
            0x21 if touch => bits([BTN_TOUCH], 0x2ff),
            0x21 if mouse => bits(BTN_LEFT..=BTN_EXTRA, 0x2ff),
            0x22 if mouse => bits([REL_X, REL_Y, REL_HWHEEL, REL_WHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES], 0x0f),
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
    fn keys_have_fingers_of_their_own() {
        let t = open(Kind::Touch);
        let d = crate::device::current();
        let at = |x: f32, y: f32| ((x * d.width as f32) as i32, (y * d.height as f32) as i32);
        let ms = |n: u64| Now { host: 1_000_000_000 + n * 1_000_000, ..NOW };
        // The mouse's finger and a key's, together.
        post(Host::Down(0.5, 0.5));
        [Some((0.25, 0.5)), Some((0.25, 0.25)), Some((0.25, 0.125)), None].into_iter().for_each(|p| post(Host::Touch(2, p)));
        deliver(ms(0));
        let e = events(&t);
        assert_eq!(e.iter().filter(|e| e.1 == ABS_MT_TRACKING_ID).count(), 2);
        assert_eq!(e.iter().filter(|e| (e.0, e.1) == (EV_KEY, BTN_TOUCH)).count(), 1);
        assert!(e.contains(&(EV_ABS, ABS_MT_SLOT, 2)) && pending());
        // It rests, moves to the last place, and lifts.
        deliver(ms(10));
        assert_eq!(events(&t), []);
        deliver(ms(40));
        let e = events(&t);
        assert_eq!(e[0], (EV_ABS, ABS_MT_POSITION_X, at(0.25, 0.0).0));
        assert_eq!(e[1], (EV_ABS, ABS_MT_POSITION_Y, at(0.0, 0.125).1));
        assert_eq!(e[4], (EV_ABS, ABS_MT_TRACKING_ID, -1));
        assert!(!e.contains(&(EV_KEY, BTN_TOUCH, 0)), "the mouse's still touches");
        post(Host::Up);
        deliver(ms(50));
        let e = events(&t);
        assert_eq!((e[0], e[3]), ((EV_ABS, ABS_MT_SLOT, 0), (EV_KEY, BTN_TOUCH, 0)));
    }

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

    /// The mouse's events as Android's cursor takes them: the pointer's
    /// place after each report, and the other events. Checks that no two
    /// times are such that Android would work out a speed from them.
    #[derive(Default)]
    struct Cursor {
        at: (i32, i32),
        last: u64,
    }

    impl Cursor {
        fn read(&mut self, c: &Ref) -> Vec<(i32, i32, Vec<(u16, u16, i32)>)> {
            let d = crate::device::current();
            let (mut by, mut rest, mut out) = ((0, 0), Vec::new(), Vec::new());
            let mut b = [0u8; 24];
            while c.borrow_mut().read(&mut b).is_ok() {
                let n = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
                let t = n(0) * 1_000_000 + n(8);
                assert!(t == self.last || t > self.last + 40_000, "{} then {t} us", self.last);
                self.last = t;
                match (u16::from_le_bytes([b[16], b[17]]), u16::from_le_bytes([b[18], b[19]]), i32::from_le_bytes(b[20..].try_into().unwrap())) {
                    (EV_REL, REL_X, v) => by.0 = v,
                    (EV_REL, REL_Y, v) => by.1 = v,
                    (EV_SYN, SYN_REPORT, _) => {
                        self.at.0 = (self.at.0 + by.0).clamp(0, d.width as i32 - 1);
                        self.at.1 = (self.at.1 + by.1).clamp(0, d.height as i32 - 1);
                        by = (0, 0);
                        out.push((self.at.0, self.at.1, std::mem::take(&mut rest)));
                    }
                    e => rest.push(e),
                }
            }
            out
        }
    }

    /// A pixel of a window as large as the display.
    fn spot(x: i32, y: i32) -> Spot {
        let d = crate::device::current();
        Spot { at: [x, y], of: [d.width as i32, d.height as i32] }
    }

    fn at_ms(ms: u64) -> Now {
        Now { mono: 5_000_000_000 + ms * 1_000_000, real: 9_000_000_000 + ms * 1_000_000, host: ms * 1_000_000 }
    }

    #[test]
    fn the_mouse_is_there_on_a_desktop_only() {
        assert_eq!(kind_of("/dev/input/event2", true), Some(Kind::Mouse));
        assert_eq!(kind_of("/dev/input/event2", false), None);
        assert_eq!((files_of(true).len(), files_of(false).len()), (3, 2));
        let (m, has) = (open(Kind::Mouse), |b: &[u8], c: u16| b[c as usize / 8] >> (c % 8) & 1 == 1);
        // EventHub: BTN_MOUSE, REL_X and REL_Y make a cursor; no key, touch
        // or gamepad button may make it more than that.
        let (keys, rel) = (query(&m, 0x21, 96), query(&m, 0x22, 8));
        assert_eq!((0..768).filter(|&c| has(&keys, c)).collect::<Vec<_>>(), (BTN_LEFT..=BTN_EXTRA).collect::<Vec<_>>());
        assert!([REL_X, REL_Y, REL_WHEEL, REL_HWHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES].iter().all(|&c| has(&rel, c)));
        assert_eq!(query(&m, 0x23, 8), [0; 8]);
        assert!(has(&query(&m, 0x20, 4), EV_REL) && !has(&query(&m, 0x20, 4), EV_ABS) && !has(&query(&m, 0x09, 4), INPUT_PROP_DIRECT));
        assert_eq!(query(&m, 0x06, 79), b"HyperFluid Mouse\0");
        assert!(m.borrow_mut().ioctl(2 << 30 | 24 << 16 | 0x4540, |_| Err(EINVAL)).is_err(), "no ABS_X");
    }

    #[test]
    fn the_pointer_is_where_the_cursor_is() {
        let (m, t) = (open(Kind::Mouse), open(Kind::Touch));
        // Android's pointer starts anywhere.
        let mut c = Cursor { at: (333, 444), last: 0 };
        for i in 0..400i32 {
            let (x, y) = (100 + i * 37 % 600, 200 + i * 91 % 700);
            post(Host::MouseMove(spot(x, y)));
            deliver(at_ms(i as u64 * 7));
            let got = c.read(&m);
            assert_eq!(got.last().unwrap(), &(x, y, vec![]));
            assert_eq!(got.len(), if i == 0 { 2 } else { 1 }, "over a corner at first only");
        }
        // Knocked off its place, it is right again after an edge.
        c.at = (5, 6);
        let d = crate::device::current();
        let w = d.width as i32;
        for (x, y) in [(w - 1, 50), (60, 0), (300, 301)] {
            post(Host::MouseMove(spot(x, y)));
        }
        deliver(at_ms(5000));
        assert_eq!(c.read(&m).last().unwrap(), &(300, 301, vec![]));
        assert!(!t.borrow().readable() && POINTER.with(Cell::get));
    }

    /// Android 17 moves its pointer more or less than what is asked.
    #[test]
    fn a_scaled_pointer_is_where_the_cursor_is() {
        let m = open(Kind::Mouse);
        set_gain(Some(37));
        let gain = GAIN.with(Cell::get);
        let d = crate::device::current();
        let (w, h) = (d.width as i32, d.height as i32);
        let mut at = [333.0f64, 444.0];
        for i in 0..400i32 {
            let to = match i % 50 {
                49 => (w - 1, 0),
                _ => (100 + i * 37 % 600, 200 + i * 91 % 700),
            };
            post(Host::MouseMove(spot(to.0, to.1)));
            deliver(at_ms(i as u64 * 7));
            let mut b = [0u8; 24];
            while m.borrow_mut().read(&mut b).is_ok() {
                let (ty, axis, v) = (b[16], b[18] as usize, i32::from_le_bytes(b[20..].try_into().unwrap()));
                if ty as u16 == EV_REL {
                    at[axis] = (at[axis] + v as f64 * gain).clamp(0.0, [w, h][axis] as f64 - 1.0);
                }
            }
            assert!((at[0] - to.0 as f64).abs() <= gain / 2.0 + 1e-6 && (at[1] - to.1 as f64).abs() <= gain / 2.0 + 1e-6, "{i}: {at:?} for {to:?}");
        }
        set_gain(None);
    }

    /// With an even pointer motion follows closely, whatever the times.
    #[test]
    fn an_even_pointer_keeps_up() {
        let m = open(Kind::Mouse);
        set_gain(Some(37));
        paced();
        let gain = GAIN.with(Cell::get);
        let d = crate::device::current();
        let mut at = [0.0f64; 2];
        let mut moves = 0;
        for ms in 0..1000u64 {
            let to = (100 + ms as i32 % 500, 200 + ms as i32 % 300);
            post(Host::MouseMove(spot(to.0, to.1)));
            deliver(at_ms(ms));
            if ms % 100 == 50 {
                post(Host::MouseLeave);
            }
            let mut b = [0u8; 24];
            let before = at;
            while m.borrow_mut().read(&mut b).is_ok() {
                let (ty, axis, v) = (b[16], b[18] as usize, i32::from_le_bytes(b[20..].try_into().unwrap()));
                if ty as u16 == EV_REL {
                    let to = at[axis] + v as f64 * gain;
                    assert!(axis == 0 || to > 0.0, "a push at the top opens the notifications");
                    at[axis] = to.clamp(0.0, [d.width, d.height][axis] as f64 - 1.0);
                }
            }
            moves += (at != before) as u32;
        }
        PACED.with(|p| p.set(false));
        set_gain(None);
        assert!(moves > 150, "{moves}");
    }

    /// Where the guest's kernel gives events their times, motion waits.
    #[test]
    fn a_paced_pointer_gets_there_before_the_click() {
        let m = open(Kind::Mouse);
        paced();
        let mut pointer = Cursor::default();
        let mut got = Vec::new();
        for ms in 0..400u64 {
            match ms {
                0..=99 => post(Host::MouseMove(spot(10 + ms as i32, 20))),
                100 => post(Host::Button(BTN_LEFT, true, spot(300, 40))),
                101 => post(Host::Button(BTN_LEFT, false, spot(300, 40))),
                102 => post(Host::MouseMove(spot(5, 6))),
                _ => {}
            }
            deliver(at_ms(ms));
            // (When it came: what the guest's kernel would say.)
            let before = pointer.last;
            pointer.last = 0;
            let new = pointer.read(&m);
            if !new.is_empty() {
                got.extend(new.into_iter().map(|e| (ms, e)));
            }
            pointer.last = before;
        }
        PACED.with(|p| p.set(false));
        let moves: Vec<_> = got.iter().filter(|g| g.1.2.is_empty()).collect();
        assert!(moves.windows(2).all(|w| w[1].0 >= w[0].0 + 41), "{got:?}");
        let clicks: Vec<_> = got.iter().filter(|g| !g.1.2.is_empty()).map(|g| (g.1.0, g.1.1, g.1.2[0])).collect();
        assert_eq!(clicks, [(300, 40, (EV_KEY, BTN_LEFT, 1)), (300, 40, (EV_KEY, BTN_LEFT, 0))]);
        assert_eq!((pointer.at, pending()), ((5, 6), false));
    }

    #[test]
    fn a_scaled_window_reaches_every_edge() {
        let d = crate::device::current();
        let (w, h) = (d.width as i32, d.height as i32);
        for of in [[w, h], [w / 3, h / 3], [w * 2, h * 2], [401, 777]] {
            let p = |x, y| Spot { at: [x, y], of }.pixel();
            assert_eq!(p(0, 0), (0, 0));
            assert_eq!(p(of[0] - 1, of[1] - 1), (w - 1, h - 1));
            assert_eq!(p(-50, of[1] + 50), (0, h - 1), "a drag outside");
            assert!((1..of[0]).all(|x| p(x, 0).0 >= p(x - 1, 0).0));
        }
        assert!((0..w).all(|x| spot(x, 0).pixel().0 == x));
    }

    #[test]
    fn clicks_drags_and_letting_go() {
        let m = open(Kind::Mouse);
        let mut c = Cursor::default();
        post(Host::MouseMove(spot(10, 20)));
        deliver(at_ms(0));
        c.read(&m);
        for e in [
            Host::Button(BTN_LEFT, true, spot(30, 40)),
            Host::MouseMove(spot(50, 60)),
            Host::MouseLeave, // (held: it stays)
            Host::Button(BTN_RIGHT, true, spot(50, 60)),
            Host::Button(BTN_LEFT, false, spot(70, 60)),
        ] {
            post(e);
        }
        deliver(at_ms(9));
        let key = |b, v| vec![(EV_KEY, b, v)];
        assert_eq!(c.read(&m), [
            (30, 40, vec![]),
            (30, 40, key(BTN_LEFT, 1)),
            (50, 60, vec![]),
            (50, 60, key(BTN_RIGHT, 1)),
            (70, 60, vec![]),
            (70, 60, key(BTN_LEFT, 0)),
        ]);
        assert_eq!(query(&m, 0x18, 96)[BTN_RIGHT as usize / 8], 2, "still held");
        // The window loses the focus; the button's own release is no news.
        for e in [Host::Release, Host::MouseLost, Host::Button(BTN_RIGHT, false, spot(70, 60)), Host::Button(BTN_SIDE, true, spot(70, 60)), Host::MouseLost] {
            post(e);
        }
        deliver(at_ms(100));
        assert_eq!(c.read(&m), [(70, 60, key(BTN_RIGHT, 0)), (70, 60, key(BTN_SIDE, 1)), (70, 60, key(BTN_SIDE, 0))]);
    }

    #[test]
    fn the_mouse_wheel_and_leaving() {
        let m = open(Kind::Mouse);
        let mut c = Cursor::default();
        post(Host::Scroll(0, 120, spot(10, 20)));
        deliver(at_ms(0));
        assert_eq!(c.read(&m).last().unwrap(), &(10, 20, vec![(EV_REL, REL_WHEEL_HI_RES, 120), (EV_REL, REL_WHEEL, 1)]));
        for (x, y) in [(0, -80), (0, -80), (0, 30), (-240, 0)] {
            post(Host::Scroll(x, y, spot(10, 20)));
        }
        deliver(at_ms(20));
        let got: Vec<_> = c.read(&m).into_iter().map(|e| e.2).collect();
        assert_eq!(got, [
            vec![(EV_REL, REL_WHEEL_HI_RES, -80)],
            vec![(EV_REL, REL_WHEEL_HI_RES, -80), (EV_REL, REL_WHEEL, -1)],
            vec![(EV_REL, REL_WHEEL_HI_RES, 30)],
            vec![(EV_REL, REL_HWHEEL_HI_RES, -240), (EV_REL, REL_HWHEEL, -2)],
        ]);
        let d = crate::device::current();
        let (w, h, bar) = (d.width as i32, d.height as i32, (d.dpi * 56 / 160) as i32);
        post(Host::MouseLeave);
        post(Host::MouseLeave);
        deliver(at_ms(100));
        assert_eq!(c.read(&m), [(w - 1, bar, vec![])], "out of the way, and not on a bar");
        post(Host::MouseMove(spot(11, 12)));
        deliver(at_ms(120));
        assert_eq!(c.read(&m), [(0, h - 1, vec![]), (11, 12, vec![])], "entering");
    }

    #[test]
    fn a_reader_that_fell_behind_finds_the_pointer_again() {
        // (Different places in the queue for the loss to happen at.)
        for n in QUEUE as i32 / 2 - 6..QUEUE as i32 / 2 + 6 {
            let m = open(Kind::Mouse);
            for i in 0..n {
                post(Host::MouseMove(spot(100 + i % 2, 100)));
            }
            post(Host::MouseMove(spot(7, 8)));
            deliver(at_ms(0));
            let bottom = crate::device::current().height as i32 - 1;
            // Like Android, take nothing between a loss and the next report.
            let (mut at, mut by, mut skip) = ((900, 900), (0, 0), false);
            loop {
                let got = events(&m);
                if got.is_empty() {
                    break;
                }
                for e in got {
                    match e {
                        (EV_SYN, SYN_DROPPED, _) => (skip, by) = (true, (0, 0)),
                        (EV_SYN, _, _) => {
                            if !std::mem::take(&mut skip) {
                                at = ((at.0 + by.0).max(0), (at.1 + by.1).clamp(0, bottom));
                            }
                            by = (0, 0);
                        }
                        (EV_REL, REL_X, v) => by.0 = v,
                        (_, _, v) => by.1 = v,
                    }
                }
            }
            // (If the loss was the last thing, the next motion puts it right.)
            let known = STATE.with(|s| s.borrow().mouse.at);
            assert!(known.is_none() || (known, at) == (Some((7.0, 8.0)), (7, 8)), "{n}: {known:?} {at:?}");
            post(Host::MouseMove(spot(9, 9)));
            deliver(at_ms(100));
            for e in events(&m) {
                match e {
                    (EV_REL, REL_X, v) => by.0 = v,
                    (EV_REL, REL_Y, v) => by.1 = v,
                    _ => {
                        at = ((at.0 + by.0).max(0), (at.1 + by.1).clamp(0, bottom));
                        by = (0, 0);
                    }
                }
            }
            assert_eq!(at, (9, 9), "{n}");
        }
    }
}
