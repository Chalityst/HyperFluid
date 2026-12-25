//! The guest's sound card (virtio-snd): one playback stream, played by
//! [`crate::snd`]'s player.
//!
//! Android's audio driver gives a buffer of some 20 ms at a time. Its frames
//! go to the player at once; the guest gets the buffer back when they are
//! due to have been played, by the host's clock, which makes that the card's
//! speed. (The player evens out what the PC's sound card differs from it.)
//!
//! There is no microphone: Android's driver then gives apps silence.

use super::pci::{Request, Settings, Virtio, Worker};
use super::Ram;
use crate::snd::Out;
use crate::whp::Interrupter;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SLOT: u8 = 15;

/// Its queues (1 is for events).
const CONTROL: usize = 0;
const TX: usize = 2;
const RX: usize = 3;

const OK: u32 = 0x8000;
const BAD: u32 = 0x8001;
const NO: u32 = 0x8002;

/// Virtio's numbers for 16-bit samples, and for rates in Hz.
const S16: u8 = 5;
const RATES: [u32; 13] = [5512, 8000, 11025, 16000, 22050, 32000, 44100, 48000, 64000, 88200, 96000, 176_400, 192_000];

fn get32(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
}

/// The stream. `T` is what the guest gets back for a buffer.
struct Stream<T> {
    rate: u32,
    channels: usize,
    running: bool,
    /// Buffers in the guest's order, each with its number of frames.
    queued: VecDeque<(T, u64)>,
    /// When the first of them began to play, or would have.
    from: Instant,
    out: Option<Out>,
}

impl<T> Stream<T> {
    fn new() -> Stream<T> {
        Stream { rate: 48000, channels: 2, running: false, queued: VecDeque::new(), from: Instant::now(), out: None }
    }

    /// A control request: the answer, and whether every buffer must go back
    /// before it.
    fn control(&mut self, r: &[u8], now: Instant) -> (Vec<u8>, bool) {
        let say = |status: u32| (status.to_le_bytes().to_vec(), false);
        let code = get32(r, 0);
        if (0x101..=0x105).contains(&code) && get32(r, 4) != 0 {
            return say(BAD); // there is one stream
        }
        match code {
            0x100 => {
                // PCM_INFO {code, first, count, size}
                if (get32(r, 4), get32(r, 8), get32(r, 12)) != (0, 1, 32) {
                    return say(BAD);
                }
                let mut a = OK.to_le_bytes().to_vec();
                a.extend([0; 8]); // node, features
                a.extend((1u64 << S16).to_le_bytes());
                a.extend(((1u64 << RATES.len()) - 1).to_le_bytes());
                a.extend([0, 1, 2, 0, 0, 0, 0, 0]); // playback, 1 to 2 channels
                (a, false)
            }
            0x101 => {
                // SET_PARAMS {code, stream, buffer, period, features, channels, format, rate, pad}
                let (Some(&[channels, format, rate, _]), 0) = (r.get(20..24), get32(r, 16)) else { return say(BAD) };
                let (Some(&rate), S16, 1..=2) = (RATES.get(rate as usize), format, channels) else { return say(NO) };
                if self.running {
                    return say(BAD);
                }
                (self.rate, self.channels, self.out) = (rate, channels as usize, None);
                say(OK)
            }
            0x102 => {
                // PREPARE
                let rate = self.rate;
                self.out.get_or_insert_with(|| Out::new(rate));
                say(OK)
            }
            0x103 => {
                // RELEASE. (The player still plays what it has. It learns how
                // much to hold back from each sound anew.)
                (self.running, self.out) = (false, None);
                (OK.to_le_bytes().to_vec(), true)
            }
            0x104 => {
                if !self.running {
                    (self.running, self.from) = (true, now);
                }
                say(OK)
            }
            0x105 => {
                self.running = false;
                say(OK)
            }
            _ => say(NO),
        }
    }

    /// A buffer from the guest: play it.
    fn push(&mut self, back: T, data: &[u8], now: Instant) {
        let sample = |c: &[u8]| i16::from_le_bytes([c[0], c[1]]);
        let frames: Vec<[i16; 2]> = data.chunks_exact(2 * self.channels).map(|f| [sample(f), sample(&f[f.len() - 2..])]).collect();
        if self.queued.is_empty() {
            self.from = now;
        }
        self.queued.push_back((back, frames.len() as u64));
        if let Some(o) = &mut self.out {
            o.push(&frames);
        }
    }

    /// When the first buffer has been played.
    fn due(&self) -> Option<Instant> {
        let (_, frames) = self.queued.front().filter(|_| self.running)?;
        Some(self.from + Duration::from_nanos(frames * 1_000_000_000 / self.rate as u64))
    }

    /// The next buffer that has been played by now.
    fn played(&mut self, now: Instant) -> Option<T> {
        // (The next one began then, not now: a late look costs no time.)
        self.from = self.due().filter(|t| *t <= now)?;
        self.queued.pop_front().map(|q| q.0)
    }
}

pub fn start(ram: Ram, irq: Interrupter) -> Arc<Virtio> {
    let mut c = [0u8; 64];
    c[4] = 1; // {jacks, streams, channel maps}
    let dev = Virtio::new(SLOT, (25, 4), 0, Settings::Fixed(c), 4, ram, irq);
    let w = Worker::new(dev.clone());
    std::thread::spawn(move || serve(w, ram));
    dev
}

/// What the guest wrote in a request.
fn written(ram: &Ram, r: &Request) -> Vec<u8> {
    let mut b = Vec::new();
    for &(at, len, _) in r.parts.iter().filter(|p| !p.2) {
        b.extend_from_slice(ram.bytes(at, len).unwrap_or_default());
    }
    b
}

/// Put an answer where the guest left room for it: its length.
fn answer(ram: &Ram, r: &Request, mut a: &[u8]) -> u32 {
    let all = a.len();
    for &(at, len, _) in r.parts.iter().filter(|p| p.2) {
        let n = len.min(a.len());
        if let Some(b) = ram.bytes(at, n) {
            b.copy_from_slice(&a[..n]);
        }
        a = &a[n..];
    }
    (all - a.len()) as u32
}

fn serve(mut w: Worker, ram: Ram) {
    let mut s = Stream::<Request>::new();
    let trace = std::env::var("HF_SOUND").is_ok_and(|v| v == "debug");
    // A buffer goes back with {status, bytes of delay}.
    let status = |s: u32| [s.to_le_bytes(), [0; 4]].concat();
    loop {
        let most = s.due().map(|t| t.saturating_duration_since(Instant::now()));
        if !w.wait(most) {
            s = Stream::new();
        }
        let mut back = Vec::new();
        // (What a request to stop or start is about came before it.)
        while let Some(r) = w.take(TX) {
            let b = written(&ram, &r);
            if get32(&b, 0) == 0 && b.len() >= 4 {
                s.push(r, &b[4..], Instant::now());
            } else {
                back.push((r, BAD));
            }
        }
        let now = Instant::now();
        while let Some(r) = s.played(now) {
            back.push((r, OK));
        }
        let mut answers = Vec::new();
        while let Some(r) = w.take(CONTROL) {
            let b = written(&ram, &r);
            let (a, all) = s.control(&b, now);
            if trace {
                eprintln!("[sound] {:#x} {:?}: {:#x}, {} queued", get32(&b, 0), b.get(8..), get32(&a, 0), s.queued.len());
            }
            if all {
                back.extend(s.queued.drain(..).map(|q| (q.0, OK)));
            }
            answers.push((r, a));
        }
        for (r, code) in &back {
            w.done(TX, r, answer(&ram, r, &status(*code)));
        }
        if !back.is_empty() {
            w.tell(TX);
        }
        for (r, a) in &answers {
            w.done(CONTROL, r, answer(&ram, r, a));
        }
        if !answers.is_empty() {
            w.tell(CONTROL);
        }
        // Nothing records, and nothing happens to tell of: the event
        // queue's buffers stay where they are.
        let mut any = false;
        while let Some(r) = w.take(RX) {
            w.done(RX, &r, answer(&ram, &r, &status(BAD)));
            any = true;
        }
        if any {
            w.tell(RX);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(s: &mut Stream<u32>, words: &[u32], now: Instant) -> (Vec<u8>, bool) {
        s.control(&words.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<_>>(), now)
    }

    #[test]
    fn the_card_says_what_it_can() {
        let (mut s, t) = (Stream::new(), Instant::now());
        let (a, _) = ask(&mut s, &[0x100, 0, 1, 32], t);
        assert_eq!((a.len(), get32(&a, 0), get32(&a, 12), &a[28..31]), (36, OK, 32, &[0, 1, 2][..]));
        assert_eq!(get32(&ask(&mut s, &[0x100, 0, 2, 32], t).0, 0), BAD);
        assert_eq!(get32(&ask(&mut s, &[1, 0, 1, 24], t).0, 0), NO);
        let set = |channels, format, rate| u32::from_le_bytes([channels, format, rate, 0]);
        assert_eq!(get32(&ask(&mut s, &[0x101, 0, 0, 0, 0, set(3, S16, 7)], t).0, 0), NO);
        assert_eq!(get32(&ask(&mut s, &[0x101, 0, 0, 0, 0, set(2, S16, 99)], t).0, 0), NO);
        assert_eq!(get32(&ask(&mut s, &[0x101, 0, 0, 0], t).0, 0), BAD, "too short");
        assert_eq!(get32(&ask(&mut s, &[0x101, 1, 0, 0, 0, set(2, S16, 7)], t).0, 0), BAD, "another stream");
    }

    #[test]
    fn buffers_come_back_when_they_have_been_played() {
        let (mut s, t) = (Stream::new(), Instant::now());
        let ms = |n| t + Duration::from_millis(n);
        let buffer = [0; 960 * 4]; // 20 ms
        for i in 1..=3 {
            s.push(i, &buffer, t);
        }
        assert_eq!((s.due(), s.played(ms(500))), (None, None), "not started");
        ask(&mut s, &[0x104, 0], ms(100));
        assert_eq!((s.played(ms(119)), s.played(ms(120)), s.played(ms(120))), (None, Some(1), None));
        // A late look: both have been played, and no time was lost.
        assert_eq!((s.played(ms(165)), s.played(ms(165)), s.played(ms(165))), (Some(2), Some(3), None));
        // It ran out: the next buffer plays from when it comes.
        s.push(4, &buffer, ms(200));
        assert_eq!((s.played(ms(219)), s.played(ms(220))), (None, Some(4)));
        s.push(5, &buffer, ms(220));
        ask(&mut s, &[0x105, 0], ms(221));
        assert_eq!(s.played(ms(400)), None, "stopped");
        assert!(ask(&mut s, &[0x103, 0], ms(400)).1, "all go back at the end");
    }
}
