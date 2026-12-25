//! Sound: a virtual ALSA card with one playback device, and the thread that
//! plays it on the host.
//!
//! Android's audio HAL opens `/dev/snd/pcmC0D0p` (tinyalsa) and writes 16-bit
//! frames to it. The card runs by the guest's clock: a write returns when all
//! but a buffer's worth of what was written has been played, so Android sees
//! an ordinary sound card that is never late. The frames go to the host's
//! player at once; that much earlier than they are due, which covers most of
//! the times when the guest falls behind.
//!
//! The host's sound card has a clock of its own, a little faster or slower
//! than the guest's. The player keeps a small reserve of frames, and when it
//! grows or shrinks, plays a fraction of a percent faster or slower. When
//! frames come too late, it keeps a larger reserve from then on.
//!
//! There is no recording device: apps that record get silence from the HAL.
//!
//! Sound is played while the window is shown (`HF_SOUND=1`: always,
//! `HF_SOUND=0`: never). `HF_SOUND_FILE=<name>.wav` also writes what Android
//! plays there.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{Seek, SeekFrom, Write};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const PCM: &str = "/dev/snd/pcmC0D0p";
pub const CONTROL: &str = "/dev/snd/controlC0";

const EAGAIN: i64 = 11;
const EINVAL: i64 = 22;
const ENOTTY: i64 = 25;
const EBADFD: i64 = 77;

pub fn is(path: &str) -> bool {
    path == PCM || path == CONTROL
}

pub type Ref = Rc<RefCell<Card>>;

/// An open device of the card.
pub enum Card {
    Control,
    Pcm(Box<Pcm>),
}

pub fn open(path: &str) -> Ref {
    Rc::new(RefCell::new(if path == CONTROL { Card::Control } else { Card::Pcm(Box::default()) }))
}

/// What a command does besides changing its argument.
#[derive(Debug, PartialEq)]
pub enum Then {
    Done,
    /// Take this many bytes from this guest address to [`Card::play`].
    Play { from: u64, frames: u64, bytes: u64 },
    /// Return when the guest's clock is there.
    Wait(u64),
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
enum State {
    #[default]
    Open = 0,
    Setup = 1,
    Prepared = 2,
    Running = 3,
    Paused = 6,
}

#[derive(Default)]
pub struct Pcm {
    state: State,
    rate: u64,
    channels: usize,
    /// In frames.
    buffer: u64,
    /// A block: the card tells of its progress after each.
    period: u64,
    start_at: u64,
    avail_min: u64,
    /// Frames written, and played by the time `at` (ns).
    written: u64,
    played: u64,
    at: u64,
    out: Option<Out>,
}

fn get32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn get64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn put64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn name(b: &mut [u8], at: usize, s: &str) {
    b[at..at + s.len()].copy_from_slice(s.as_bytes());
}

/// The size of the argument that a command's number tells.
pub fn size(cmd: u64) -> usize {
    (cmd >> 16 & 0x3fff) as usize
}

impl Card {
    /// An ioctl: `arg` is its argument's contents (as long as [`size`]),
    /// `now` the guest's monotonic clock.
    pub fn ioctl(&mut self, cmd: u64, arg: &mut [u8], now: u64, nonblock: bool) -> Result<Then, i64> {
        // (Each argument is at least as long as its fields used here.)
        let long = |n: usize| if arg.len() < n { Err(EINVAL) } else { Ok(()) };
        match (self, (cmd >> 8 & 0xff) as u8, cmd & 0xff) {
            (Card::Control, b'U', 0x00) => {
                long(4)?;
                put32(arg, 0, 2 << 16 | 8); // the protocol: 2.0.8
            }
            (Card::Control, b'U', 0x01) => {
                // CARD_INFO {card, pad, id[16], driver[16], name[32], longname[80], ..., mixername[80]}
                long(376)?;
                arg.fill(0);
                for (at, s) in [(8, "HyperFluid"), (24, "HyperFluid"), (40, "HyperFluid"), (72, "HyperFluid sound"), (168, "HyperFluid")] {
                    name(arg, at, s);
                }
            }
            (Card::Control, b'U', 0x10) => {
                // ELEM_LIST {offset, space, used, count}: no controls
                long(16)?;
                put32(arg, 8, 0);
                put32(arg, 12, 0);
            }
            (Card::Control, b'U', 0x16) => {} // SUBSCRIBE_EVENTS: none come
            (Card::Pcm(p), b'A', n) => return p.ioctl(n, arg, now, nonblock),
            _ => return Err(ENOTTY),
        }
        Ok(Then::Done)
    }

    /// When a program that waits for room goes on (the guest's clock).
    /// `None`: not by itself.
    pub fn room_at(&self) -> Option<u64> {
        match self {
            Card::Pcm(p) => p.room_at(),
            Card::Control => None, // it waits for events: there are none
        }
    }

    pub fn written(&self) -> u64 {
        if let Card::Pcm(p) = self { p.written } else { 0 }
    }

    /// The frames of a [`Then::Play`]. Returns when the write is over.
    pub fn play(&mut self, data: &[u8], now: u64) -> u64 {
        match self {
            Card::Pcm(p) => p.play(data, now),
            Card::Control => now,
        }
    }
}

/// A range of a hardware parameter (`struct snd_interval`).
#[derive(Clone, Copy, Debug)]
struct Range(u64, u64);

const SAMPLE_BITS: usize = 8;
const CHANNELS: usize = 10;
const RATE: usize = 11;
const PERIOD_SIZE: usize = 13;
const PERIODS: usize = 15;
const BUFFER_SIZE: usize = 17;

/// `struct snd_pcm_hw_params`: where an interval is.
fn interval(k: usize) -> usize {
    260 + (k - SAMPLE_BITS) * 12
}

fn range(b: &[u8], k: usize) -> Range {
    let at = interval(k);
    let (lo, hi, bits) = (get32(b, at) as u64, get32(b, at + 4) as u64, get32(b, at + 8));
    // (Open ends don't count themselves.)
    Range(lo + (bits & 1) as u64, hi.saturating_sub((bits >> 1 & 1) as u64))
}

fn put_range(b: &mut [u8], k: usize, r: Range) {
    let at = interval(k);
    put32(b, at, r.0.min(u32::MAX as u64) as u32);
    put32(b, at + 4, r.1.min(u32::MAX as u64) as u32);
    put32(b, at + 8, 4); // whole numbers
}

impl Range {
    fn and(self, o: Range) -> Result<Range, i64> {
        let r = Range(self.0.max(o.0), self.1.min(o.1));
        if r.0 > r.1 { Err(EINVAL) } else { Ok(r) }
    }

    /// The value in the range nearest to `v`.
    fn near(self, v: u64) -> Range {
        let v = v.clamp(self.0, self.1);
        Range(v, v)
    }
}

/// HW_REFINE and HW_PARAMS: narrow the parameters to what the card can do,
/// and to one choice if `choose`.
fn refine(b: &mut [u8], choose: bool) -> Result<[u64; 4], i64> {
    // Masks: written with `write`, interleaved; 16 bits; the standard kind.
    for (k, bit) in [(0, 3), (1, 2), (2, 0)] {
        let at = 4 + k * 32;
        let has = get32(b, at) >> bit & 1 != 0;
        b[at..at + 32].fill(0);
        if !has {
            return Err(EINVAL);
        }
        put32(b, at, 1 << bit);
    }
    range(b, SAMPLE_BITS).and(Range(16, 16))?;
    let mut channels = range(b, CHANNELS).and(Range(1, 2))?;
    let mut rate = range(b, RATE).and(Range(8000, 192_000))?;
    let mut period = range(b, PERIOD_SIZE).and(Range(16, 65536))?;
    let mut periods = range(b, PERIODS).and(Range(2, 64))?;
    let mut buffer = range(b, BUFFER_SIZE).and(Range(period.0 * periods.0, period.1 * periods.1))?;
    if choose {
        channels = channels.near(2);
        rate = rate.near(48000);
        period = period.near(1024);
        // (The buffer is a whole number of periods.)
        periods = periods.and(Range(buffer.0.div_ceil(period.0), buffer.1 / period.0))?.near(4);
        buffer = Range(period.0 * periods.0, period.0 * periods.0);
    }
    let frame = Range(2 * channels.0, 2 * channels.1);
    let bytes = |r: Range| Range(r.0 * frame.0, r.1 * frame.1);
    let time = |r: Range| Range(r.0 * 1_000_000 / rate.1, r.1 * 1_000_000 / rate.0);
    let all = [Range(16, 16), Range(frame.0 * 8, frame.1 * 8), channels, rate, time(period), period, bytes(period), periods, time(buffer), buffer, bytes(buffer), Range(0, 0)];
    for (k, r) in all.into_iter().enumerate() {
        put_range(b, SAMPLE_BITS + k, r);
    }
    put32(b, 516, u32::MAX); // cmask: anything may have changed
    put32(b, 520, 0x0009_0100); // info: interleaved, can pause
    put32(b, 524, 16); // msbits
    put32(b, 528, rate.0 as u32);
    put32(b, 532, 1);
    put64(b, 536, 0);
    Ok([channels.0, rate.0, period.0, periods.0])
}

impl Pcm {
    fn ns(&self, frames: u64) -> u64 {
        frames * 1_000_000_000 / self.rate.max(1)
    }

    /// Play up to `now`. (A card that runs out of frames waits for more:
    /// no overrun is ever reported.)
    fn run(&mut self, now: u64) {
        if self.state != State::Running {
            return;
        }
        let n = (now.saturating_sub(self.at) as u128 * self.rate as u128 / 1_000_000_000) as u64;
        if self.played + n >= self.written {
            (self.played, self.at) = (self.written, now);
        } else {
            self.played += n;
            self.at += self.ns(n);
        }
    }

    fn start(&mut self, now: u64) {
        self.state = State::Running;
        self.at = now;
    }

    fn stop(&mut self) {
        if self.state != State::Open {
            self.state = State::Setup;
        }
        self.played = self.written;
    }

    fn boundary(&self) -> u64 {
        let mut b = self.buffer.max(1);
        while b * 2 <= i64::MAX as u64 - self.buffer {
            b *= 2;
        }
        b
    }

    fn ioctl(&mut self, n: u64, arg: &mut [u8], now: u64, nonblock: bool) -> Result<Then, i64> {
        let len = arg.len();
        let long = |n: usize| if len < n { Err(EINVAL) } else { Ok(()) };
        self.run(now);
        match n {
            0x00 => {
                long(4)?;
                put32(arg, 0, 2 << 16 | 15);
            }
            0x01 => {
                // INFO {device, subdevice, stream, card, id[64], name[80],
                // subname[32], class, subclass, subdevices, available, ...}
                long(288)?;
                arg.fill(0);
                name(arg, 16, "HyperFluid");
                name(arg, 80, "HyperFluid playback");
                name(arg, 160, "subdevice #0");
                put32(arg, 200, 1);
                put32(arg, 204, 1);
            }
            0x02..=0x04 => {} // timestamps: which clock (there is one)
            0x10 => {
                long(608)?;
                refine(arg, false)?;
            }
            0x11 => {
                long(608)?;
                if matches!(self.state, State::Running | State::Paused) {
                    return Err(EBADFD);
                }
                let [channels, rate, period, periods] = refine(arg, true)?;
                *self = Pcm { state: State::Setup, rate, channels: channels as usize, buffer: period * periods, period, start_at: 1, avail_min: period, ..Pcm::default() };
                self.out = Some(Out::new(rate as u32));
            }
            0x12 => *self = Pcm::default(),
            _ if self.state == State::Open => return Err(EBADFD),
            0x13 => {
                // SW_PARAMS {mode, step, sleep, pad, avail_min, align, start,
                // stop, silence threshold and size, boundary, ...}
                long(72)?;
                self.avail_min = get64(arg, 16).max(1);
                self.start_at = get64(arg, 32).max(1);
                put64(arg, 64, self.boundary());
            }
            0x20 | 0x24 => {
                long(80)?;
                arg.fill(0);
                put32(arg, 0, self.state as u32);
                for at in [8, 24] {
                    put64(arg, at, now / 1_000_000_000);
                    put64(arg, at + 8, now % 1_000_000_000);
                }
                put64(arg, 40, self.written);
                put64(arg, 48, self.played);
                put64(arg, 56, self.written - self.played);
                put64(arg, 64, self.avail());
                put64(arg, 72, self.avail());
            }
            0x21 => {
                long(8)?;
                put64(arg, 0, self.written - self.played);
            }
            0x22 => {} // HWSYNC
            0x23 => {
                // SYNC_PTR {flags, pad, status {state, pad, hw_ptr, time} [64],
                // control {appl_ptr, avail_min} [64]}. The flags say what to
                // read; `written` changes by writes alone.
                long(88)?;
                if get32(arg, 0) & 4 == 0 {
                    self.avail_min = get64(arg, 80).max(1);
                }
                put64(arg, 72, self.written);
                put64(arg, 80, self.avail_min);
                put32(arg, 8, self.state as u32);
                put64(arg, 16, self.played);
                put64(arg, 24, now / 1_000_000_000);
                put64(arg, 32, now % 1_000_000_000);
            }
            0x40 | 0x41 => {
                (self.written, self.played) = (0, 0);
                self.state = State::Prepared;
            }
            0x42 if self.state == State::Prepared => self.start(now),
            0x42 => return Err(EBADFD),
            0x43 => {
                self.stop();
                if let Some(o) = &self.out {
                    o.clear();
                }
            }
            0x44 => {
                let end = now + self.ns(self.written - self.played);
                self.stop();
                return Ok(Then::Wait(end));
            }
            0x45 => match (long(4).map(|()| get32(arg, 0))?, self.state) {
                (0, State::Paused) => self.start(now),
                (1.., State::Running) => self.state = State::Paused,
                _ => return Err(EBADFD),
            },
            0x50 => {
                // WRITEI_FRAMES {result, buffer, frames}
                long(24)?;
                if matches!(self.state, State::Setup | State::Paused) {
                    return Err(EBADFD);
                }
                let mut frames = get64(arg, 16);
                if nonblock {
                    frames = frames.min(self.avail());
                    if frames == 0 && get64(arg, 16) != 0 {
                        return Err(EAGAIN);
                    }
                }
                // (No more than a second at a time.)
                frames = frames.min(self.rate);
                put64(arg, 0, frames);
                return Ok(Then::Play { from: get64(arg, 8), frames, bytes: frames * 2 * self.channels as u64 });
            }
            _ => return Err(ENOTTY),
        }
        Ok(Then::Done)
    }

    /// How many frames there is room for.
    fn avail(&self) -> u64 {
        self.buffer.saturating_sub(self.written - self.played)
    }

    /// When there is room for a block. A program that waits is not woken for
    /// less, or it would come back for each few frames.
    fn room_at(&self) -> Option<u64> {
        let want = self.avail_min.max(self.period).min(self.buffer);
        let most = self.buffer - want;
        let queued = self.written - self.played;
        match self.state {
            State::Running if queued > most => Some(self.at + ((queued - most) * 1_000_000_000).div_ceil(self.rate.max(1))),
            State::Prepared | State::Paused if queued > most => None,
            _ => Some(0),
        }
    }

    fn play(&mut self, data: &[u8], now: u64) -> u64 {
        PLAYING.set(now + 200_000_000);
        let sample = |c: &[u8]| i16::from_le_bytes([c[0], c[1]]);
        let frames: Vec<[i16; 2]> = data.chunks_exact(2 * self.channels.max(1)).map(|f| [sample(f), sample(&f[f.len() - 2..])]).collect();
        self.run(now);
        if self.played == self.written {
            self.at = now;
        }
        self.written += frames.len() as u64;
        if let Some(o) = &mut self.out {
            o.push(&frames);
        }
        let queued = self.written - self.played;
        if self.state == State::Prepared && queued >= self.start_at.min(self.buffer) {
            self.start(now);
        }
        if queued > self.buffer { self.at + self.ns(queued - self.buffer) } else { now }
    }
}

/// Where a device's frames go.
pub struct Out {
    rate: u32,
    queue: Option<Arc<Mutex<Queue>>>,
}

impl Out {
    pub fn new(rate: u32) -> Out {
        let set = |k: &str| std::env::var(k).ok();
        let on = match set("HF_SOUND").as_deref() {
            Some("0") => false,
            Some(_) => true,
            None => set("HF_DISPLAY").is_none_or(|v| v != "0"),
        };
        Out { rate, queue: on.then(|| player::add(rate)) }
    }

    pub fn push(&mut self, frames: &[[i16; 2]]) {
        if let Some(q) = &self.queue {
            q.lock().unwrap().push(frames);
            player::wake();
        }
        FILE.with_borrow_mut(|f| {
            let f = f.get_or_insert_with(|| std::env::var("HF_SOUND_FILE").ok().and_then(|p| Wav::new(&p, self.rate)));
            if let Some(w) = f {
                w.add(frames);
            }
        });
    }

    fn clear(&self) {
        if let Some(q) = &self.queue {
            q.lock().unwrap().frames.clear();
        }
    }
}

// Sound was played lately: until this time of the guest's clock.
thread_local!(static PLAYING: std::cell::Cell<u64> = const { std::cell::Cell::new(0) });

/// Is something playing? Then the guest's clock must go as fast as the
/// host's, or its frames come too late.
pub fn playing(now: u64) -> bool {
    now < PLAYING.get()
}

thread_local!(static FILE: RefCell<Option<Option<Wav>>> = const { RefCell::new(None) });

/// `HF_SOUND_FILE`.
struct Wav(std::fs::File, u32);

impl Wav {
    fn new(path: &str, rate: u32) -> Option<Wav> {
        let mut f = std::fs::File::create(path).ok()?;
        let mut h = Vec::from(*b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0");
        h.extend(rate.to_le_bytes());
        h.extend((rate * 4).to_le_bytes());
        h.extend(*b"\x04\0\x10\0data\0\0\0\0");
        f.write_all(&h).ok()?;
        Some(Wav(f, 0))
    }

    fn add(&mut self, frames: &[[i16; 2]]) {
        let data: Vec<u8> = frames.iter().flatten().flat_map(|s| s.to_le_bytes()).collect();
        self.1 = self.1.saturating_add(data.len() as u32);
        let Wav(f, len) = self;
        let mut write = || -> std::io::Result<()> {
            f.seek(SeekFrom::End(0))?;
            f.write_all(&data)?;
            f.seek(SeekFrom::Start(4))?;
            f.write_all(&len.saturating_add(36).to_le_bytes())?;
            f.seek(SeekFrom::Start(40))?;
            f.write_all(&len.to_le_bytes())
        };
        let _ = write();
    }
}

/// The player's rate.
const HOST_RATE: f64 = 48000.0;

/// The frames of one device on their way to the host's sound card.
pub struct Queue {
    frames: VecDeque<[f32; 2]>,
    rate: f64,
    /// Where between two frames it is.
    part: f64,
    /// The reserve to keep, in frames: how many are left at least, just
    /// before more come.
    reserve: f64,
    /// The least there was lately, and since when.
    least: usize,
    since: Instant,
    /// Faster (above 0) or slower, as a fraction.
    speed: f64,
    /// It ran out: gather a reserve before going on.
    waiting: bool,
    pushed: Instant,
    /// How often it ran out while playing.
    late: u32,
}

impl Queue {
    fn new(rate: u32) -> Queue {
        let rate = rate as f64;
        let now = Instant::now();
        Queue { frames: VecDeque::new(), rate, part: 0.0, reserve: rate * 0.03, least: usize::MAX, since: now, speed: 0.0, waiting: true, pushed: now, late: 0 }
    }

    fn push(&mut self, frames: &[[i16; 2]]) {
        // (Something is wrong with either clock past a second.)
        if self.frames.len() as f64 > self.rate {
            self.frames.clear();
        }
        self.frames.extend(frames.iter().map(|f| f.map(|s| s as f32 / 32768.0)));
        self.pushed = Instant::now();
    }

    /// Add the next frames to `out`. False: there is nothing left to play.
    fn mix(&mut self, out: &mut [[f32; 2]], now: Instant) -> bool {
        // The last of a sound is played when no more comes.
        let last = now.duration_since(self.pushed) > Duration::from_millis(150);
        if self.waiting {
            if self.frames.is_empty() || (self.frames.len() as f64) < self.reserve && !last {
                return !self.frames.is_empty();
            }
            self.waiting = false;
            (self.least, self.since) = (usize::MAX, now);
        }
        let step = self.rate / HOST_RATE * (1.0 + self.speed);
        for o in out {
            // A curve through four frames, between the middle two.
            if self.frames.len() < 4 {
                self.waiting = true;
                self.frames.clear();
                self.part = 0.0;
                if !last {
                    self.late += 1;
                    self.reserve = (self.reserve + self.rate * 0.02).min(self.rate * 0.2);
                }
                return false;
            }
            let t = self.part as f32;
            for c in 0..2 {
                let [a, b, d, e] = [0, 1, 2, 3].map(|k| self.frames[k][c]);
                o[c] += b + 0.5 * t * (d - a + t * (2.0 * a - 5.0 * b + 4.0 * d - e + t * (3.0 * (b - d) + e - a)));
            }
            self.part += step;
            let n = self.part as usize;
            self.part -= n as f64;
            self.frames.drain(..n.min(self.frames.len()));
        }
        self.least = self.least.min(self.frames.len());
        if now.duration_since(self.since) > Duration::from_secs(1) {
            let least = self.least as f64;
            self.speed = match least / self.reserve {
                x if x < 0.6 => -0.003,
                x if x > 3.0 => 0.006,
                x if x > 1.6 => 0.003,
                _ => 0.0,
            };
            (self.least, self.since) = (usize::MAX, now);
        }
        true
    }
}

#[cfg(not(windows))]
mod player {
    use super::*;
    pub fn add(rate: u32) -> Arc<Mutex<Queue>> {
        Arc::new(Mutex::new(Queue::new(rate)))
    }
    pub fn wake() {}
}

/// Windows' audio engine (WASAPI), on a thread of its own.
#[cfg(windows)]
mod player {
    use super::*;
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::OnceLock;

    type Handle = *mut c_void;
    type Guid = [u32; 4];

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(reserved: Handle, how: u32) -> i32;
        fn CoCreateInstance(class: *const Guid, outer: Handle, context: u32, id: *const Guid, out: *mut Handle) -> i32;
        fn CoTaskMemFree(p: *mut u16);
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateEventW(security: *const c_void, manual: i32, set: i32, name: *const u16) -> Handle;
        fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
        fn GetCurrentThread() -> Handle;
        fn SetThreadPriority(t: Handle, p: i32) -> i32;
    }

    /// Calls method `$n` of a COM object.
    macro_rules! com {
        ($o:expr, $n:expr, ($($t:ty: $v:expr),*) -> $r:ty) => {{
            let o: Handle = $o;
            let f: unsafe extern "system" fn(Handle $(, $t)*) -> $r = std::mem::transmute(*(*o.cast::<*const *const c_void>()).add($n));
            f(o $(, $v)*)
        }};
    }

    /// A COM object, released with this.
    struct Com(Handle);

    impl Com {
        /// What a call that makes one gave.
        fn made(r: i32, h: Handle) -> Result<Com, i32> {
            if r < 0 || h.is_null() { Err(r) } else { Ok(Com(h)) }
        }
    }

    impl Drop for Com {
        fn drop(&mut self) {
            unsafe { com!(self.0, 2, () -> u32) };
        }
    }

    type Queues = Mutex<Vec<Arc<Mutex<Queue>>>>;

    static QUEUES: Queues = Mutex::new(Vec::new());
    static THREAD: OnceLock<std::thread::Thread> = OnceLock::new();

    pub fn add(rate: u32) -> Arc<Mutex<Queue>> {
        let q = Arc::new(Mutex::new(Queue::new(rate)));
        QUEUES.lock().unwrap().push(q.clone());
        THREAD.get_or_init(|| std::thread::Builder::new().name("sound".into()).spawn(run).unwrap().thread().clone());
        q
    }

    /// There is something to play.
    pub fn wake() {
        if let Some(t) = THREAD.get() {
            t.unpark();
        }
    }

    fn waiting() -> bool {
        QUEUES.lock().unwrap().iter().any(|q| !q.lock().unwrap().frames.is_empty())
    }

    /// Mix what there is. False: nothing.
    fn fill(out: &mut [[f32; 2]]) -> bool {
        out.fill([0.0; 2]);
        let now = Instant::now();
        let mut any = false;
        QUEUES.lock().unwrap().retain(|q| {
            let more = q.lock().unwrap().mix(out, now);
            any |= more;
            // (A closed device's last frames are still played.)
            let keep = more || Arc::strong_count(q) > 1;
            if !keep && std::env::var("HF_SOUND").is_ok_and(|v| v == "debug") {
                eprintln!("[sound] a device closed; it ran out {} times", q.lock().unwrap().late);
            }
            keep
        });
        for s in out.iter_mut().flatten() {
            *s = s.clamp(-1.0, 1.0);
        }
        any
    }

    fn run() {
        unsafe {
            CoInitializeEx(null_mut(), 0);
            SetThreadPriority(GetCurrentThread(), 15);
        }
        let mut told = false;
        loop {
            if !waiting() {
                std::thread::park_timeout(Duration::from_secs(5));
                continue;
            }
            // (Ends when nothing plays any more, or when Windows' output
            // is another one now: then this starts over with that.)
            if let Err(e) = unsafe { play() } {
                if !told {
                    eprintln!("[sound] no sound from Windows now ({e:#x}); trying again");
                    told = true;
                }
                // Without a sound card frames go nowhere, in time.
                std::thread::sleep(Duration::from_millis(500));
                fill(&mut vec![[0.0; 2]; HOST_RATE as usize / 2]);
            } else {
                told = false;
            }
        }
    }

    /// The name of the output that Windows uses.
    unsafe fn name(device: &Com) -> Vec<u16> {
        unsafe {
            let mut p: *mut u16 = null_mut();
            if com!(device.0, 5, (*mut *mut u16: &mut p) -> i32) < 0 || p.is_null() {
                return vec![];
            }
            let n = (0..).take_while(|k| *p.add(*k) != 0).count();
            let v = std::slice::from_raw_parts(p, n).to_vec();
            CoTaskMemFree(p);
            v
        }
    }

    unsafe fn play() -> Result<(), i32> {
        unsafe {
            // CLSID_MMDeviceEnumerator, IID_IMMDeviceEnumerator
            let mut h = null_mut();
            let r = CoCreateInstance(&[0xbcde_0395, 0x467c_e52f, 0x57c4_3d8e, 0x2e69_9192], null_mut(), 1, &[0xa956_64d2, 0x4f35_9614, 0x8dde_46a7, 0xe617_36b6], &mut h);
            let devices = Com::made(r, h)?;
            let output = || {
                let mut h = null_mut();
                let r = com!(devices.0, 4, (u32: 0, u32: 0, *mut Handle: &mut h) -> i32); // GetDefaultAudioEndpoint
                Com::made(r, h)
            };
            let device = output()?;
            let id = name(&device);
            let mut h = null_mut();
            // Activate IAudioClient
            let r = com!(device.0, 3, (*const Guid: &[0x1cb9_ad4c, 0x4c32_dbfa, 0xf5c2_78b1, 0xb203_a768], u32: 1, Handle: null_mut(), *mut Handle: &mut h) -> i32);
            let client = Com::made(r, h)?;
            let ok = |r: i32| if r < 0 { Err(r) } else { Ok(()) };
            // Two channels of 32-bit floats: {tag, channels, rate, bytes per
            // second and frame, bits, extra}. Windows converts them to what
            // the output takes. In 1/10 us: a buffer of 40 ms.
            let rate = HOST_RATE as u32;
            let format: [u16; 9] = [3, 2, rate as u16, (rate >> 16) as u16, (rate * 8) as u16, (rate * 8 >> 16) as u16, 8, 32, 0];
            ok(com!(client.0, 3, (u32: 0, u32: 0x8804_0000, i64: 400_000, i64: 0, *const u16: format.as_ptr(), Handle: null_mut()) -> i32))?;
            thread_local!(static EVENT: Handle = unsafe { CreateEventW(null_mut(), 0, 0, null_mut()) });
            let event = EVENT.with(|e| *e);
            ok(com!(client.0, 13, (Handle: event) -> i32))?;
            let mut size = 0u32;
            ok(com!(client.0, 4, (*mut u32: &mut size) -> i32))?;
            let mut h = null_mut();
            let r = com!(client.0, 14, (*const Guid: &[0xf294_acfc, 0x4483_3146, 0xdcad_bfa7, 0xe260_c2a7], *mut Handle: &mut h) -> i32);
            let render = Com::made(r, h)?;
            let mut started = false;
            let mut played = Instant::now();
            let mut looked = Instant::now();
            loop {
                let mut queued = 0u32;
                ok(com!(client.0, 6, (*mut u32: &mut queued) -> i32))?;
                let n = size.saturating_sub(queued);
                if n > 0 {
                    let mut p: *mut [f32; 2] = null_mut();
                    ok(com!(render.0, 3, (u32: n, *mut *mut [f32; 2]: &mut p) -> i32))?;
                    if fill(std::slice::from_raw_parts_mut(p, n as usize)) {
                        played = Instant::now();
                    }
                    ok(com!(render.0, 4, (u32: n, u32: 0) -> i32))?;
                }
                if !started {
                    ok(com!(client.0, 10, () -> i32))?;
                    started = true;
                }
                if played.elapsed() > Duration::from_secs(3) {
                    break;
                }
                if looked.elapsed() > Duration::from_secs(1) {
                    looked = Instant::now();
                    if output().is_ok_and(|d| name(&d) != id) {
                        break;
                    }
                }
                WaitForSingleObject(event, 100);
            }
            com!(client.0, 11, () -> i32); // Stop
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    /// `struct snd_pcm_hw_params` as tinyalsa fills it.
    fn params(channels: u32, rate: u32, period: u32, periods: u32) -> Vec<u8> {
        let mut b = vec![0; 608];
        b[4..100].fill(0xff);
        for k in SAMPLE_BITS..20 {
            put32(&mut b, interval(k) + 4, u32::MAX);
        }
        for (k, bit) in [(0, 3), (1, 2)] {
            b[4 + k * 32..36 + k * 32].fill(0);
            put32(&mut b, 4 + k * 32, 1 << bit);
        }
        for (k, v) in [(CHANNELS, channels), (RATE, rate), (PERIOD_SIZE, period), (PERIODS, periods)] {
            put_range(&mut b, k, Range(v as u64, v as u64));
        }
        b
    }

    fn cmd(n: u64) -> u64 {
        (b'A' as u64) << 8 | n
    }

    fn ready() -> Card {
        let mut c = Card::Pcm(Box::default());
        assert_eq!(c.ioctl(cmd(0x40), &mut [], 0, false), Err(EBADFD), "nothing is set up yet");
        let mut p = params(2, 48000, 480, 4);
        assert_eq!(c.ioctl(cmd(0x11), &mut p, 0, false), Ok(Then::Done));
        assert_eq!((range(&p, BUFFER_SIZE).0, range(&p, BUFFER_SIZE).1), (1920, 1920));
        if let Card::Pcm(p) = &mut c {
            p.out = None;
        }
        let mut s = vec![0; 136];
        put64(&mut s, 32, 960); // start with half a buffer
        assert_eq!(c.ioctl(cmd(0x13), &mut s, 0, false), Ok(Then::Done));
        assert_eq!(get64(&s, 64) % 1920, 0);
        assert_eq!(c.ioctl(cmd(0x40), &mut [], 0, false), Ok(Then::Done));
        c
    }

    fn write(c: &mut Card, frames: u64, now: u64) -> u64 {
        let mut x = vec![0; 24];
        put64(&mut x, 16, frames);
        assert_eq!(c.ioctl(cmd(0x50), &mut x, now, false), Ok(Then::Play { from: 0, frames, bytes: frames * 4 }));
        assert_eq!(get64(&x, 0), frames);
        c.play(&vec![0; frames as usize * 4], now)
    }

    fn delay(c: &mut Card, now: u64) -> u64 {
        let mut x = vec![0; 8];
        c.ioctl(cmd(0x21), &mut x, now, false).unwrap();
        get64(&x, 0)
    }

    #[test]
    fn the_card_keeps_the_guests_time() {
        let mut c = ready();
        assert_eq!(write(&mut c, 480, 0), 0);
        assert_eq!(delay(&mut c, 50 * MS), 480, "it starts with half a buffer");
        assert_eq!(write(&mut c, 480, 100 * MS), 100 * MS);
        assert_eq!(delay(&mut c, 105 * MS), 720);
        // 720 and 1920 frames are 720 too many: 15 ms.
        assert_eq!(write(&mut c, 1920, 105 * MS), 120 * MS);
        assert_eq!(delay(&mut c, 1000 * MS), 0, "it ran out");
        assert_eq!(write(&mut c, 480, 1000 * MS), 1000 * MS);
        assert_eq!(delay(&mut c, 1005 * MS), 240, "and goes on from there");
        assert_eq!(c.ioctl(cmd(0x44), &mut [], 1005 * MS, false), Ok(Then::Wait(1010 * MS)));
    }

    #[test]
    fn a_full_card_refuses_without_waiting() {
        let mut c = ready();
        assert_eq!(write(&mut c, 1920, 0), 0);
        let mut x = vec![0; 24];
        put64(&mut x, 16, 480);
        assert_eq!(c.ioctl(cmd(0x50), &mut x, 0, true), Err(EAGAIN));
        assert_eq!(c.room_at(), Some(10 * MS), "a block of 480 frames");
        assert_eq!(c.ioctl(cmd(0x50), &mut x, 5 * MS, true), Ok(Then::Play { from: 0, frames: 240, bytes: 960 }));
    }

    #[test]
    fn formats_the_card_lacks_are_refused() {
        assert!(refine(&mut params(6, 48000, 480, 4), true).is_err());
        let mut p = params(2, 48000, 480, 4);
        put32(&mut p, 36, 1 << 10); // 32 bits
        assert!(refine(&mut p, true).is_err());
        assert_eq!(refine(&mut params(1, 44100, 256, 3), true), Ok([1, 44100, 256, 3]));
        // Short arguments are errors, not crashes.
        for n in 0..=0xff {
            let _ = ready().ioctl(cmd(n), &mut [0; 3], 0, false);
            let _ = Card::Control.ioctl((b'U' as u64) << 8 | n, &mut [0; 3], 0, false);
        }
    }

    #[test]
    fn the_player_follows_a_clock_that_is_off() {
        // The guest's clock is 0.1% fast, and it writes 1088 frames at once.
        let mut q = Queue::new(48000);
        let t0 = Instant::now();
        let (mut due, mut most, mut n) = (0.0, 0, 0usize);
        for ms10 in 0..60_00u64 {
            let now = t0 + Duration::from_millis(ms10 * 10);
            while due <= ms10 as f64 * 480.0 * 1.001 {
                let wave: Vec<_> = (0..1088).map(|k| [((n + k) as f64 * 0.05).sin() as f32; 2].map(|s| (s * 20000.0) as i16)).collect();
                n += 1088;
                q.push(&wave);
                q.pushed = now;
                due += 1088.0;
            }
            let mut out = [[0.0; 2]; 480];
            q.mix(&mut out, now);
            assert!(out.iter().flatten().all(|s| s.abs() < 0.7));
            if ms10 > 3000 {
                most = most.max(q.frames.len());
                assert!(!q.waiting);
            }
        }
        assert!(q.late <= 1, "ran out {} times", q.late);
        assert!(most < 48000 / 5, "{most} frames behind");
    }

    #[test]
    fn a_short_sound_is_played_to_its_end() {
        let mut q = Queue::new(48000);
        q.push(&[[8192; 2]; 500]);
        let t = q.pushed;
        let mut out = [[0.0; 2]; 480];
        assert!(q.mix(&mut out, t), "it waits for more");
        assert_eq!(out[100][0], 0.0);
        assert!(q.mix(&mut out, t + Duration::from_millis(200)));
        assert_eq!(out[100][0], 0.25);
        assert!(!q.mix(&mut out, t + Duration::from_millis(210)));
        assert_eq!(q.late, 0);
    }
}
