//! Android's emulator devices for [`super`]'s computer, as the guest
//! kernel's drivers (`goldfish_pipe`, `goldfish_sync`,
//! `goldfish_address_space`) know them, and the thread that draws.
//!
//! [`crate::gpu`] and the display window belong to one thread. Processors
//! only hand it what programs write, in order, and go on; they wait for it
//! when a program reads an answer.

use super::{input, pci, Ram, IOAPIC};
use crate::whp::Interrupter;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// The devices' registers, and their pins on the I/O APIC.
pub const PIPE: u64 = 0xfe00_0000;
pub const PIPE_PIN: u32 = 16;
pub const SYNC: u64 = 0xfe00_1000;
pub const SYNC_PIN: u32 = 17;

/// The memory shared with the renderer, where [`crate::gpu`] expects it.
pub const AREA: u64 = crate::gpu::PHYS_BASE;
pub const AREA_SIZE: u64 = 512 << 20;
/// The PCI slot of the device that hands it out.
pub const SLOT: u8 = 8;

/// The I/O APIC: 24 pins, each a message to send when it rises.
struct Pins {
    state: Mutex<([u32; 64], u32)>,
    irq: Interrupter,
}

impl Pins {
    /// The register that is selected, and the selection itself (at 0).
    fn read(&self, at: u64) -> u32 {
        let s = self.state.lock().unwrap();
        match (at, s.1) {
            (0, k) => k,
            (0x10, 1) => 23 << 16 | 0x11,
            (0x10, k @ 0x10..0x40) => s.0[k as usize],
            _ => 0,
        }
    }

    fn write(&self, at: u64, v: u32) {
        let mut s = self.state.lock().unwrap();
        match (at, s.1 as usize) {
            (0, _) => s.1 = v & 0xff,
            (0x10, k @ 0x10..0x40) => {
                // (Bit 12, which the guest can't write, notes a rise while
                // the pin was masked.)
                let late = k % 2 == 0 && s.0[k] & 0x1000 != 0;
                s.0[k] = if k % 2 == 0 { v & !0x1000 } else { v };
                if late {
                    self.send(&mut s.0, k);
                }
            }
            _ => {}
        }
    }

    fn send(&self, regs: &mut [u32; 64], k: usize) {
        let (low, high) = (regs[k], regs[k + 1]);
        if low & 0x1_0000 != 0 {
            regs[k] |= 0x1000;
        } else {
            self.irq.message(0xfee0_0000 | high >> 24 << 12 | (low >> 11 & 1) << 2, low & 0x7ff);
        }
    }

    fn raise(&self, pin: u32) {
        self.send(&mut self.state.lock().unwrap().0, 0x10 + 2 * pin as usize);
    }
}

/// One open pipe, between processors and the renderer.
#[derive(Default)]
struct Pipe {
    state: Mutex<PipeState>,
    news: Condvar,
    /// The device to tell of answers, if this one came through it.
    tell: Option<Arc<pci::Virtio>>,
}

#[derive(Default)]
struct PipeState {
    /// Answers not yet read.
    out: VecDeque<u8>,
    /// Bytes written that the renderer has not taken.
    waiting: usize,
    /// Wake a reader when there is an answer.
    wake: bool,
    /// The service's name was sent; and whether there is such a service.
    named: bool,
    known: Option<bool>,
}

enum Job {
    Write(u32, Arc<Pipe>, Vec<u8>),
    Close(u32),
    /// Tell this fence timeline that what was sent so far is drawn.
    Fence(u64),
    /// Save what is on show in this file, and answer.
    Picture(String, mpsc::Sender<bool>),
    /// The computer is off: answer, and draw no more.
    Stop(mpsc::Sender<bool>),
}

struct Shared {
    ram: Ram,
    pins: Pins,
    jobs: Mutex<VecDeque<Job>>,
    /// The renderer waits for [`crate::hv::done_event`].
    asleep: AtomicBool,
    /// Pipes to wake: (id, flags).
    signals: Mutex<Vec<(u32, u32)>>,
    /// The window was closed.
    closed: AtomicBool,
    /// Android has started.
    started: AtomicBool,
    /// Fence timelines to advance, and by how much.
    fences: Mutex<VecDeque<(u64, u32)>>,
}

const WAKE_READ: u32 = 2;
const WAKE_WRITE: u32 = 4;

impl Shared {
    fn send(&self, j: Job) {
        self.jobs.lock().unwrap().push_back(j);
        if self.asleep.swap(false, SeqCst) {
            crate::hv::wake();
        }
    }

    fn signal(&self, id: u32, flags: u32) {
        let mut s = self.signals.lock().unwrap();
        match s.iter_mut().find(|x| x.0 == id) {
            Some(x) => x.1 |= flags,
            None => s.push((id, flags)),
        }
        // (An interrupt with nothing to tell would count as a stray one.)
        if s.len() == 1 {
            self.pins.raise(PIPE_PIN);
        }
    }
}

/// Registers' values, and what is open.
#[derive(Default)]
struct Regs {
    signal: u64,
    signal_count: u32,
    open: u64,
    sync: [u32; 8],
    /// Command buffer and pipe, by id.
    pipes: HashMap<u32, (u64, Arc<Pipe>)>,
}

/// A pipe that comes another way than through this device (see
/// [`super::vsock`]).
pub struct Remote {
    shared: Arc<Shared>,
    id: u32,
    pipe: Arc<Pipe>,
}

impl Remote {
    /// The first write names the service.
    pub fn write(&self, data: Vec<u8>) {
        self.pipe.state.lock().unwrap().waiting += data.len();
        self.shared.send(Job::Write(self.id, self.pipe.clone(), data));
    }

    /// Answers, at most `n` bytes; none if there is no such service.
    pub fn read(&self, n: usize) -> Option<Vec<u8>> {
        let mut s = self.pipe.state.lock().unwrap();
        let n = n.min(s.out.len());
        (s.known != Some(false)).then(|| s.out.drain(..n).collect())
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.shared.send(Job::Close(self.id));
    }
}

pub struct Devices {
    shared: Arc<Shared>,
    regs: Mutex<Regs>,
}

/// Room for a command's parts (one page: pointers from 0x18, sizes from
/// 0xa98).
const PARTS: u32 = 336;
const ERR_INVAL: i32 = -1;
const ERR_AGAIN: i32 = -2;

impl Devices {
    pub fn new(ram: Ram, irq: Interrupter, area: usize, begun: Instant, hands: Vec<input::Feed>) -> Devices {
        let shared = Arc::new(Shared {
            ram,
            pins: Pins { state: Mutex::new(([0x1_0000; 64], 0)), irq },
            jobs: Default::default(),
            asleep: AtomicBool::new(false),
            signals: Default::default(),
            closed: AtomicBool::new(false),
            started: AtomicBool::new(false),
            fences: Default::default(),
        });
        let s = shared.clone();
        // (Like the disks' threads, it ends with this program.)
        std::thread::Builder::new().name("renderer".into()).stack_size(16 << 20).spawn(move || render(&s, area, begun, hands)).expect("a thread");
        Devices { shared, regs: Default::default() }
    }

    pub fn closed(&self) -> bool {
        self.shared.closed.load(SeqCst)
    }

    /// The window is there again.
    pub fn reopen(&self) {
        self.shared.closed.store(false, SeqCst);
    }

    pub fn started(&self) -> bool {
        self.shared.started.load(SeqCst)
    }

    /// End the renderer: the program must not end while it draws.
    pub fn stop(&self) {
        let (tx, rx) = mpsc::channel();
        self.shared.send(Job::Stop(tx));
        let _ = rx.recv_timeout(Duration::from_secs(5));
    }

    /// Save what is on show as a BMP image.
    pub fn picture(&self, path: &str) -> bool {
        let (tx, rx) = mpsc::channel();
        self.shared.send(Job::Picture(path.into(), tx));
        rx.recv_timeout(Duration::from_secs(5)).unwrap_or(false)
    }

    /// Opens pipes that tell `dev` of their answers.
    pub fn opener(&self) -> impl FnMut(&Arc<pci::Virtio>) -> Remote + Send + 'static {
        let shared = self.shared.clone();
        // (The guest's own numbers are small.)
        let mut id = 1 << 31;
        move |dev| {
            id += 1;
            Remote { shared: shared.clone(), id, pipe: Arc::new(Pipe { tell: Some(dev.clone()), ..Default::default() }) }
        }
    }

    pub fn read(&self, gpa: u64) -> Option<u32> {
        let at = gpa & 0xfff;
        Some(match gpa & !0xfff {
            IOAPIC => self.shared.pins.read(at),
            PIPE => match at {
                0x24 => 2, // the version
                0x30 => self.signalled(),
                _ => 0,
            },
            SYNC => match at {
                0 => {
                    self.fence_command();
                    0
                }
                _ => self.regs.lock().unwrap().sync.get(at as usize / 4).copied().unwrap_or(0),
            },
            _ => return None,
        })
    }

    pub fn write(&self, gpa: u64, v: u32) -> bool {
        let at = gpa & 0xfff;
        match gpa & !0xfff {
            IOAPIC => self.shared.pins.write(at, v),
            PIPE if at == 0 => self.command(v),
            PIPE => {
                let mut r = self.regs.lock().unwrap();
                let (low, high) = (v as u64, (v as u64) << 32);
                match at {
                    0x04 => r.signal = r.signal & 0xffff_ffff | high,
                    0x08 => r.signal = r.signal & !0xffff_ffff | low,
                    0x0c => r.signal_count = v,
                    0x14 => r.open = r.open & 0xffff_ffff | high,
                    0x18 => r.open = r.open & !0xffff_ffff | low,
                    _ => {}
                }
            }
            SYNC if at == 4 => {
                // A program made a fence: it is due when the renderer has
                // done all that came before.
                let r = self.regs.lock().unwrap();
                let from = r.sync[4] as u64 | (r.sync[5] as u64) << 32;
                drop(r);
                if self.shared.ram.get::<u64>(from) == 5 {
                    self.shared.send(Job::Fence(self.shared.ram.get(from + 24)));
                }
            }
            SYNC => {
                if let Some(x) = self.regs.lock().unwrap().sync.get_mut(at as usize / 4) {
                    *x = v;
                }
            }
            _ => return false,
        }
        true
    }

    /// Give the guest the list of pipes to wake.
    fn signalled(&self) -> u32 {
        let (to, room) = {
            let r = self.regs.lock().unwrap();
            (r.signal, r.signal_count as usize)
        };
        let mut s = self.shared.signals.lock().unwrap();
        let n = s.len().min(room);
        for (i, (id, flags)) in s.drain(..n).enumerate() {
            self.shared.ram.put(to + 8 * i as u64, id);
            self.shared.ram.put(to + 8 * i as u64 + 4, flags);
        }
        if !s.is_empty() && n > 0 {
            self.shared.pins.raise(PIPE_PIN);
        }
        n as u32
    }

    /// Give the guest the next fence timeline to advance; none ends its
    /// questions.
    fn fence_command(&self) {
        let to = {
            let r = self.regs.lock().unwrap();
            r.sync[2] as u64 | (r.sync[3] as u64) << 32
        };
        let (timeline, n) = self.shared.fences.lock().unwrap().pop_front().unwrap_or((0, 0));
        self.shared.ram.put(to, timeline);
        self.shared.ram.put(to + 8, 0u64);
        self.shared.ram.put(to + 16, if n > 0 { 3u32 } else { 0 });
        self.shared.ram.put(to + 20, n);
    }

    /// The guest filled pipe `id`'s command buffer.
    fn command(&self, id: u32) {
        let ram = &self.shared.ram;
        let (at, pipe) = {
            let mut r = self.regs.lock().unwrap();
            match r.pipes.get(&id) {
                Some(p) => p.clone(),
                None => {
                    let at = ram.get::<u64>(r.open);
                    if ram.get::<u32>(at) == 1 {
                        r.pipes.insert(id, (at, Default::default()));
                        ram.put(at + 8, 0i32);
                    }
                    return;
                }
            }
        };
        // (Bytes moved: the driver counts them even when there are none.)
        ram.put(at + 0x14, 0i32);
        let status = match ram.get::<u32>(at) {
            2 => {
                self.regs.lock().unwrap().pipes.remove(&id);
                self.shared.send(Job::Close(id));
                0
            }
            3 => {
                let mut s = pipe.state.lock().unwrap();
                // (Whoever asks is woken later without asking again.)
                s.wake |= s.out.is_empty();
                2 | !s.out.is_empty() as i32
            }
            4 => self.pipe_write(id, at, &pipe),
            5 => {
                self.shared.signal(id, WAKE_WRITE);
                0
            }
            6 => self.pipe_read(at, &pipe),
            7 => {
                let mut s = pipe.state.lock().unwrap();
                if s.out.is_empty() {
                    s.wake = true;
                } else {
                    self.shared.signal(id, WAKE_READ);
                }
                0
            }
            _ => ERR_INVAL,
        };
        ram.put(at + 8, status);
        if std::env::var("HF_GPU").is_ok_and(|v| v == "2") {
            let part: Vec<u8> = self.parts(at).next().map_or(vec![], |b| b[..b.len().min(24)].to_vec());
            println!("[pipe] {id}: command {} of {} parts, first {} bytes: {status} {part:x?}", ram.get::<u32>(at), ram.get::<u32>(at + 0x10), ram.get::<u32>(at + 0xa98));
        }
    }

    /// The command's buffers.
    fn parts(&self, at: u64) -> impl Iterator<Item = &mut [u8]> {
        let ram = &self.shared.ram;
        let n = ram.get::<u32>(at + 0x10).min(PARTS) as u64;
        (0..n).filter_map(move |i| ram.bytes(ram.get(at + 0x18 + 8 * i), ram.get::<u32>(at + 0xa98 + 4 * i) as usize))
    }

    fn pipe_write(&self, id: u32, at: u64, pipe: &Arc<Pipe>) -> i32 {
        let mut data = Vec::new();
        self.parts(at).for_each(|b| data.extend_from_slice(b));
        let n = data.len();
        let first = {
            let mut s = pipe.state.lock().unwrap();
            // (Not more than the renderer keeps up with.)
            while s.waiting > 16 << 20 {
                s = pipe.news.wait(s).unwrap();
            }
            s.waiting += n;
            !std::mem::replace(&mut s.named, true)
        };
        self.shared.send(Job::Write(id, pipe.clone(), data));
        let mut s = pipe.state.lock().unwrap();
        while first && s.known.is_none() {
            s = pipe.news.wait(s).unwrap();
        }
        if s.known == Some(false) {
            s.named = false;
            s.known = None;
            return ERR_INVAL;
        }
        self.shared.ram.put(at + 0x14, n as i32);
        n as i32
    }

    fn pipe_read(&self, at: u64, pipe: &Pipe) -> i32 {
        let mut s = pipe.state.lock().unwrap();
        // Most answers come within microseconds: sooner than a program can
        // be put to sleep and woken.
        let until = Instant::now() + Duration::from_millis(2);
        while s.out.is_empty() && s.waiting > 0 {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            s = pipe.news.wait_timeout(s, left).unwrap().0;
        }
        if s.out.is_empty() {
            return ERR_AGAIN;
        }
        let mut n = 0;
        for b in self.parts(at) {
            let k = b.len().min(s.out.len());
            for (b, x) in b.iter_mut().zip(s.out.drain(..k)) {
                *b = x;
            }
            n += k as i32;
        }
        self.shared.ram.put(at + 0x14, n);
        n
    }
}

/// The renderer's thread.
fn render(g: &Arc<Shared>, area: usize, begun: Instant, feeds: Vec<input::Feed>) {
    let host: crate::gpu::HostRef = Default::default();
    host.borrow_mut().meter.on = std::env::var_os("HF_STATS").is_some();
    host.borrow().shared.borrow_mut().area = Some((area, AREA_SIZE as usize));
    let mut conns: HashMap<u32, crate::gpu::ConnRef> = HashMap::new();
    let mut idle = Instant::now();
    let mut started = false;
    let mut hands = input::Hands::new(feeds, begun);
    let (mut looked, mut shots) = (Instant::now(), 0);
    let mut shown = (Instant::now(), 0);
    // The motion sensor's pipe, and when it last told something.
    let mut senses: Option<(u32, crate::gpu::ConnRef, Arc<Pipe>)> = None;
    let mut felt = Instant::now();
    loop {
        // (A kept phone takes nothing, and nobody sees it.)
        let kept = crate::frame::KEPT.load(SeqCst);
        if let Some((id, c, pipe)) = senses.as_ref().filter(|_| !kept && felt.elapsed() > Duration::from_millis(10)) {
            felt = Instant::now();
            let mut c = c.borrow_mut();
            c.feel();
            if c.readable() {
                let mut news = vec![0; c.replied() as usize];
                let _ = c.read(&mut news);
                let mut s = pipe.state.lock().unwrap();
                s.out.extend(news);
                if s.wake {
                    s.wake = false;
                    g.signal(*id, WAKE_READ);
                }
                pipe.news.notify_all();
                drop(s);
                if let Some(d) = &pipe.tell {
                    d.poke();
                }
            }
        }
        // The window's messages, also while there is always more to draw.
        if looked.elapsed() > Duration::from_millis(4) {
            crate::hostgl::pump();
            crate::gles::follow_window(&mut host.borrow_mut());
            looked = Instant::now();
        }
        let (mut h, now) = (host.borrow_mut(), Instant::now());
        let n = h.frames;
        let mut line = h.meter.answered(now, n, false);
        if crate::input::pending() {
            line = h.meter.touched(now, n).or(line);
            drop(h);
            if hands.deliver() {
                g.closed.store(true, SeqCst);
            }
        } else {
            drop(h);
        }
        if let Some(line) = line {
            println!("{:7.1} {line}", begun.elapsed().as_secs_f64());
        }
        if let (true, Ok(to)) = (crate::input::take_dump(), std::env::var("HF_SHOTS")) {
            // (Ctrl+F12, or a script: what is on show, as `<HF_SHOTS>1.bmp`...)
            shots += 1;
            crate::gles::save(&mut host.borrow_mut(), &format!("{to}{shots}.bmp"));
        }
        if let Some(to) = crate::frame::shot() {
            let ok = crate::gles::picture(&mut host.borrow_mut(), &to);
            crate::frame::say(if ok { "Saved in Pictures, HyperFluid" } else { "The screenshot could not be saved" });
        }
        let job = g.jobs.lock().unwrap().pop_front();
        // (After the job is taken: whoever sent it may have finished a
        // picture before.)
        if crate::vk::on() {
            for p in crate::vk::posts() {
                let mut h = host.borrow_mut();
                match h.buffers.get(&p.buffer).map(|b| b.tex) {
                    Some(tex) if tex != 0 => crate::gles::update(&mut h, tex, 0, 0, p.width, p.height, 0x1908, 0x1401, &p.pixels),
                    _ => {}
                }
            }
        }
        let Some(job) = job else {
            if idle.elapsed() < Duration::from_micros(50) {
                std::hint::spin_loop();
                continue;
            }
            // Windows drops what is drawn while the monitor sleeps, and a
            // quiet phone draws nothing new for long: show it once more.
            if !kept && shown.0.elapsed() > Duration::from_secs(1) {
                let mut h = host.borrow_mut();
                if h.frames == shown.1 {
                    crate::gles::post_again(&mut h);
                }
                shown = (Instant::now(), h.frames);
            }
            g.asleep.store(true, SeqCst);
            if g.jobs.lock().unwrap().is_empty() {
                // (Or until the window has a message.)
                crate::hostgl::wait(if crate::input::pending() || crate::input::shaking() { 4_000_000 } else { 100_000_000 });
                crate::hostgl::pump();
                crate::gles::follow_window(&mut host.borrow_mut());
                looked = Instant::now();
            }
            g.asleep.store(false, SeqCst);
            continue;
        };
        match job {
            Job::Write(id, pipe, data) => {
                let c = conns.entry(id).or_insert_with(|| {
                    let c = crate::gpu::Conn::new(host.clone());
                    if crate::vk::on() {
                        // (Vulkan answers from threads of its own.)
                        let (g, pipe) = (g.clone(), pipe.clone());
                        c.borrow_mut().answer = Some(Arc::new(move |b| {
                            let mut s = pipe.state.lock().unwrap();
                            s.out.extend(b);
                            if s.wake {
                                s.wake = false;
                                g.signal(id, WAKE_READ);
                            }
                            pipe.news.notify_all();
                            drop(s);
                            if let Some(d) = &pipe.tell {
                                d.poke();
                            }
                        }));
                    }
                    c
                });
                let conn = c.clone();
                let mut c = c.borrow_mut();
                let ok = c.write(&data).is_ok();
                if c.senses() && senses.as_ref().is_none_or(|s| s.0 != id) {
                    senses = Some((id, conn, pipe.clone()));
                }
                let mut answer = Vec::new();
                if c.readable() {
                    answer = vec![0; c.replied() as usize];
                    let _ = c.read(&mut answer);
                }
                let mut s = pipe.state.lock().unwrap();
                s.waiting -= data.len();
                if s.known.is_none() {
                    if std::env::var_os("HF_GPU").is_some() {
                        println!("[gpu] pipe {id}: {}", String::from_utf8_lossy(&data));
                    }
                    s.known = Some(ok);
                }
                s.out.extend(answer);
                if s.wake && !s.out.is_empty() {
                    s.wake = false;
                    g.signal(id, WAKE_READ);
                }
                pipe.news.notify_all();
                drop(s);
                if let Some(d) = &pipe.tell {
                    d.poke();
                }
            }
            Job::Close(id) => {
                if let Some(c) = conns.remove(&id) {
                    c.borrow_mut().close();
                }
                senses = senses.filter(|s| s.0 != id);
            }
            Job::Picture(path, done) => {
                let _ = done.send(crate::gles::save(&mut host.borrow_mut(), &path));
            }
            Job::Stop(done) => {
                let _ = done.send(true);
                // (The host's graphics may be used by this thread only: it
                // stays, and ends with the program.)
                loop {
                    std::thread::park();
                }
            }
            Job::Fence(timeline) => {
                let mut f = g.fences.lock().unwrap();
                match f.iter_mut().find(|x| x.0 == timeline) {
                    Some(x) => x.1 += 1,
                    None => f.push_back((timeline, 1)),
                }
                g.pins.raise(SYNC_PIN);
            }
        }
        if !started && host.borrow().started {
            started = true;
            g.started.store(true, SeqCst);
            println!("[hf] Android has started: {:.1} s, {} frames", begun.elapsed().as_secs_f64(), host.borrow().frames);
        }
        {
            let mut h = host.borrow_mut();
            let n = h.frames;
            if let Some(line) = h.meter.tick(n) {
                println!("{:.1} {line}; stops {:?}", begun.elapsed().as_secs_f64(), super::EXITS.each_ref().map(|e| e.load(SeqCst)));
            }
        }
        idle = Instant::now();
    }
}

/// The PCI device that gives programs blocks of the shared memory.
pub struct Space {
    ram: Ram,
    state: Mutex<SpaceState>,
}

struct SpaceState {
    regs: [u32; 16],
    command: u8,
    sizing: [bool; 3],
    /// Blocks in use: offset, size.
    blocks: BTreeMap<u64, u64>,
    /// Open files' pages for messages, by handle.
    pages: HashMap<u32, u64>,
    next: u32,
}

impl Space {
    pub fn new(ram: Ram) -> Space {
        Space { ram, state: Mutex::new(SpaceState { regs: [0; 16], command: 2, sizing: [false; 3], blocks: BTreeMap::new(), pages: HashMap::new(), next: 0 }) }
    }

    fn window() -> u64 {
        pci::WINDOWS + SLOT as u64 * pci::WINDOW
    }

    pub fn at(gpa: u64) -> Option<u64> {
        gpa.checked_sub(Self::window()).filter(|o| *o < pci::WINDOW)
    }

    pub fn config_read(&self, at: usize) -> u32 {
        let s = self.state.lock().unwrap();
        match at {
            0 => 0xf153_607d,
            4 => s.command as u32,
            8 => 0x0580_0001,
            0x10 if s.sizing[0] => !(pci::WINDOW as u32 - 1),
            0x10 => Self::window() as u32,
            // 64 bits, prefetchable
            0x14 if s.sizing[1] => !(AREA_SIZE as u32 - 1) | 0xc,
            0x14 => AREA as u32 | 0xc,
            0x18 if s.sizing[2] => u32::MAX,
            0x18 => (AREA >> 32) as u32,
            0x2c => 0xf153_607d,
            _ => 0,
        }
    }

    pub fn config_write(&self, at: usize, size: usize, v: u32) {
        let mut s = self.state.lock().unwrap();
        match at {
            4 => s.command = v as u8,
            0x10 | 0x14 | 0x18 if size == 4 => s.sizing[(at - 0x10) / 4] = v == u32::MAX,
            _ => {}
        }
    }

    pub fn read(&self, at: u64) -> u32 {
        self.state.lock().unwrap().regs.get(at as usize / 4).copied().unwrap_or(0)
    }

    pub fn write(&self, at: u64, v: u32) {
        let mut s = self.state.lock().unwrap();
        let s = &mut *s;
        let pair = |k: usize| s.regs[k] as u64 | (s.regs[k + 1] as u64) << 32;
        match at {
            0 => {
                let mut status = 0;
                match v {
                    1 => {
                        // A block: the first gap that is large enough.
                        let size = pair(3).max(1).div_ceil(4096).saturating_mul(4096);
                        let mut off = 0;
                        for (&b, &n) in &s.blocks {
                            if b - off >= size {
                                break;
                            }
                            off = b + n;
                        }
                        if off.saturating_add(size) <= AREA_SIZE {
                            s.blocks.insert(off, size);
                            (s.regs[3], s.regs[4]) = (size as u32, (size >> 32) as u32);
                            (s.regs[5], s.regs[6]) = (off as u32, (off >> 32) as u32);
                        } else {
                            status = 12; // ENOMEM
                        }
                    }
                    2 => status = if s.blocks.remove(&pair(5)).is_some() { 0 } else { 22 },
                    3 => {
                        s.next += 1;
                        s.regs[10] = s.next;
                    }
                    4 => {
                        s.pages.remove(&s.regs[10]);
                    }
                    5 => {
                        let page = pair(8);
                        s.pages.insert(s.regs[10], page);
                    }
                    _ => status = 25, // ENOTTY
                }
                s.regs[1] = status;
            }
            // A message to the host: its answer (metadata) is 0, success.
            0x1c | 0x34 => {
                if let Some(p) = s.pages.get(&v) {
                    self.ram.put(p + 16, 0u64);
                }
            }
            _ => {
                if let Some(r) = s.regs.get_mut(at as usize / 4) {
                    *r = v;
                }
            }
        }
    }
}
