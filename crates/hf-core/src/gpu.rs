//! The host side of Android's emulator graphics: the goldfish pipe device
//! (`/dev/goldfish_pipe_dprctd`) and the services behind it.
//!
//! A guest process opens the device and writes `pipe:<service>\0`; after
//! that the file is a byte stream to the host service:
//!
//! - `GLProcessPipe`: the guest writes a 4-byte confirmation (100) and reads
//!   back its 8-byte process id ("puid").
//! - `refcount`: gralloc names a color buffer. The file goes along with the
//!   buffer from program to program, and once all have closed it the buffer
//!   is of no more use ([`Conn::close`]). Nothing else tells so.
//! - `opengles`: the guest's GL driver (`libEGL_emulation`, gralloc,
//!   hwcomposer) writes a 4-byte client-flags word, then encoded calls.
//!   Each call is `opcode: u32, size: u32` (size counts the 8-byte header)
//!   and its arguments: 4- or 8-byte scalars, and for each pointer a 4-byte
//!   length, followed by the bytes for an input buffer. Once the call is
//!   decoded the host answers with each output buffer (at its length), then
//!   the return value. renderControl (`rc*`, opcodes 10000+) manages the
//!   host-side objects: EGL configs, contexts, surfaces, color buffers
//!   (whose pixels live here), syncs, and the posted frame.
//! - `qemud:<name>`: the emulator's control channels, as messages framed
//!   by a 4-hex-digit length. `sensors` reports no sensors (the sensors
//!   HAL starts empty instead of aborting).
//! - `multidisplay`: the emulator's second screens. There are none, so it says
//!   nothing; without it the guest's helper retries without a pause for ever.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::Rc;
use std::cell::RefCell;

const EGL_DONT_CARE: u32 = u32::MAX;

/// The OpenGL ES extensions the guest's GL reports (what the host, ANGLE,
/// supports and [`crate::gles`] translates), with the host features.
const GL_EXTENSIONS: &str = "GL_OES_EGL_image GL_OES_EGL_image_external GL_OES_EGL_image_external_essl3 \
GL_OES_EGL_sync GL_OES_depth24 GL_OES_packed_depth_stencil GL_OES_rgb8_rgba8 GL_OES_texture_npot \
GL_OES_element_index_uint GL_OES_vertex_array_object GL_OES_standard_derivatives \
GL_EXT_texture_format_BGRA8888 GL_EXT_read_format_bgra GL_EXT_texture_storage \
GL_EXT_color_buffer_half_float GL_EXT_blend_minmax GL_EXT_texture_filter_anisotropic \
ANDROID_EMU_gles_max_version_3_0 ANDROID_EMU_native_sync_v2 ANDROID_EMU_host_composition_v1 ANDROID_EMU_host_composition_v2 ANDROID_EMU_read_color_buffer_dma ";

/// The host features advertised to the guest driver (its extension string).
const HOST_FEATURES: &str = "ANDROID_EMU_gles_max_version_3_0 ANDROID_EMU_native_sync_v2 ANDROID_EMU_host_composition_v1 ANDROID_EMU_host_composition_v2 ANDROID_EMU_read_color_buffer_dma ";

/// Host-wide graphics state (shared by every process and connection).
#[derive(Default)]
pub struct Host {
    next_id: u32,
    next_puid: u64,
    /// Color buffers: id -> buffer.
    pub buffers: HashMap<u32, ColorBuffer>,
    /// Window surfaces: id -> the color buffer it draws to.
    pub(crate) surfaces: HashMap<u32, u32>,
    contexts: HashMap<u32, u32>,
    /// Color buffers that no program has any more, but that are in use here.
    ended: Vec<u32>,
    /// The color buffer last posted to the display, and how many posts.
    pub posted: Option<u32>,
    pub frames: u64,
    /// The guest said that it has started.
    pub started: bool,
    /// Calls decoded, by name (for `HF_GPU=1` and tests).
    pub calls: HashMap<&'static str, u64>,
    /// Opcodes HyperFluid does not decode yet (logged once each).
    unknown: HashMap<u32, u64>,
    /// What the guest's physical addresses mean (see [`Shared`]).
    pub shared: Rc<RefCell<Shared>>,
    pub meter: Meter,
    /// The host GPU's state (see [`crate::gles`]).
    pub(crate) gles: crate::gles::State,
}

pub type HostRef = Rc<RefCell<Host>>;

/// Where the renderer's time goes (`HF_STATS=1`): a line a second in which
/// something was drawn.
#[derive(Default)]
pub struct Meter {
    pub on: bool,
    /// Time and number of calls, by opcode.
    calls: HashMap<u32, (std::time::Duration, u32)>,
    since: Option<std::time::Instant>,
    /// Frames when the line began; the last frame, and the longest wait
    /// for one after another.
    frames: u64,
    last: (u64, Option<std::time::Instant>),
    longest: std::time::Duration,
    /// The last touch that began: when, the frames before it, and how long
    /// the first one after it took.
    touch: Option<(std::time::Instant, u64, Option<std::time::Duration>)>,
    /// The last input of any kind: a touch begins after a pause.
    input: Option<std::time::Instant>,
}

impl Meter {
    /// The window's input went to the guest. A line for the touch before, if
    /// it is still being watched.
    pub fn touched(&mut self, now: std::time::Instant, frames: u64) -> Option<String> {
        let first = self.input.replace(now).is_none_or(|t| (now - t).as_millis() >= 300);
        if !self.on || !first {
            return None;
        }
        let line = self.answered(now, frames, true);
        self.touch = Some((now, frames, None));
        line
    }

    /// How a touch was answered, once a second has passed (or at the `end`).
    pub fn answered(&mut self, now: std::time::Instant, frames: u64, end: bool) -> Option<String> {
        let (at, before, first) = self.touch.as_mut()?;
        if frames != *before && first.is_none() {
            *first = Some(now - *at);
        }
        let past = now - *at;
        if !end && (past.as_millis() < 1000 || first.is_none()) {
            return None;
        }
        let how = first.map_or("not answered".into(), |t| format!("answered after {} ms", t.as_millis()));
        let line = format!("[stats] touch {how}, {} frames in {} ms", frames - *before, past.as_millis());
        self.touch = None;
        Some(line)
    }

    fn add(&mut self, op: u32, t: std::time::Duration) {
        let c = self.calls.entry(op).or_default();
        *c = (c.0 + t, c.1 + 1);
    }

    /// Look at the number of frames; perhaps a line is due.
    pub fn tick(&mut self, frames: u64) -> Option<String> {
        if !self.on {
            return None;
        }
        let now = std::time::Instant::now();
        if frames != self.last.0 {
            if let Some(t) = self.last.1 {
                self.longest = self.longest.max(now - t);
            }
            self.last = (frames, Some(now));
        }
        let since = *self.since.get_or_insert(now);
        if (now - since).as_millis() < 1000 {
            return None;
        }
        let ms = |t: std::time::Duration| t.as_secs_f64() * 1000.0;
        let mut all: Vec<_> = self.calls.drain().collect();
        all.sort_by_key(|c| std::cmp::Reverse(c.1.0));
        let (busy, n) = all.iter().fold((0.0, 0), |s, c| (s.0 + ms(c.1.0), s.1 + c.1.1));
        let mut line = format!("[stats] {} frames, longest wait {:.0} ms, drawing {busy:.0} of {:.0} ms in {n} calls:", frames - self.frames, ms(self.longest), ms(now - since));
        for (op, (t, n)) in all.iter().take(8) {
            let name = gles_entry(*op).map_or(op.to_string(), |e| e.1.trim_start_matches("gl").to_string());
            line += &format!(" {name} {:.1}/{n}", ms(*t));
        }
        let drawn = frames != self.frames;
        (self.since, self.frames, self.longest) = (Some(now), frames, Default::default());
        drawn.then_some(line)
    }
}

/// A color buffer: an image the guest renders to, composes and posts.
pub struct ColorBuffer {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    /// RGBA, 4 bytes a pixel, rows top to bottom (without a host GPU).
    pub pixels: Vec<u8>,
    /// Its host texture (0 without a host GPU; the pixels are kept here).
    pub tex: u32,
    refs: u32,
}

impl Host {
    fn id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }

    fn create_buffer(&mut self, width: u32, height: u32, format: u32) -> u32 {
        let id = self.id();
        self.add_buffer(id, width, height, format);
        id
    }

    fn add_buffer(&mut self, id: u32, width: u32, height: u32, format: u32) {
        let tex = crate::gles::create_texture(self, width, height);
        let len = if tex != 0 { 0 } else { (width as usize).saturating_mul(height as usize).saturating_mul(4).min(64 << 20) };
        self.buffers.insert(id, ColorBuffer { width, height, format, pixels: vec![0; len], tex, refs: 1 });
    }
}

/// One open pipe file.
pub struct Conn {
    service: Service,
    /// Bytes the guest has written and the service not yet consumed.
    input: Vec<u8>,
    /// Bytes waiting for the guest to read.
    output: VecDeque<u8>,
    host: HostRef,
    /// This connection's current context and surfaces.
    cur: crate::gles::Cur,
    /// The app's number (`rcSetPuid`), and its Vulkan if it uses any.
    app: u64,
    vulkan: Option<crate::vk::Client>,
    /// The pipe that an app keeps while it runs: with it go its objects.
    alive: Option<crate::vk::App>,
    /// Where answers from other threads go.
    pub answer: Option<crate::vk::Answer>,
}

enum Service {
    /// Waiting for `pipe:<name>\0`.
    Unconnected,
    ProcessPipe,
    Refcount,
    /// `multidisplay` and others: takes everything and says nothing.
    Silent,
    /// `opengles`: has the client-flags word arrived?
    Gles { flags: bool },
    /// `qemud:sensors`: is the motion sensor on, and what it said last.
    Sensors { on: bool, last: Option<[f32; 3]> },
    /// `qemud:boot-properties`: settings to add at the start.
    Properties,
    /// `QemuMiscPipe`: the guest tells that it lives, and has started.
    Misc,
}

pub type ConnRef = Rc<RefCell<Conn>>;

impl Conn {
    pub fn new(host: HostRef) -> ConnRef {
        Rc::new(RefCell::new(Conn { service: Service::Unconnected, input: Vec::new(), output: VecDeque::new(), host, cur: Default::default(), app: 0, vulkan: None, alive: None, answer: None }))
    }

    /// The guest writes: Err(errno) if the service does not exist.
    pub fn write(&mut self, data: &[u8]) -> Result<usize, i64> {
        if let Service::Unconnected = self.service {
            let name = data.strip_suffix(&[0]).unwrap_or(data);
            let name = std::str::from_utf8(name).unwrap_or("");
            self.service = match name.strip_prefix("pipe:") {
                Some("opengles") => Service::Gles { flags: false },
                Some("GLProcessPipe") => Service::ProcessPipe,
                Some("refcount") => Service::Refcount,
                Some("multidisplay") => Service::Silent,
                Some("qemud:sensors") => Service::Sensors { on: false, last: None },
                // (Without a real Linux kernel, programs do without these.)
                Some("qemud:boot-properties") if self.vm() => Service::Properties,
                Some("QemuMiscPipe") if self.vm() => Service::Misc,
                // The host's clipboard, and touches of the fingerprint
                // sensor: nothing ever comes. Refused, Android would try
                // again at once, thousands of times a second.
                Some("clipboard" | "qemud:fingerprintlisten") if self.vm() => Service::Silent,
                _ => {
                    if std::env::var_os("HF_GPU").is_some() {
                        eprintln!("[gpu] no pipe service {name:?}");
                    }
                    return Err(crate::vfs::errno::ENOENT);
                }
            };
            return Ok(data.len());
        }
        self.input.extend_from_slice(data);
        self.serve();
        Ok(data.len())
    }

    /// The guest reads what the host has answered.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, i64> {
        if self.output.is_empty() {
            return Err(crate::vfs::errno::EAGAIN);
        }
        let n = buf.len().min(self.output.len());
        for (b, x) in buf.iter_mut().zip(self.output.drain(..n)) {
            *b = x;
        }
        Ok(n)
    }

    pub fn senses(&self) -> bool {
        matches!(self.service, Service::Sensors { .. })
    }

    /// Tell what the motion sensor feels, if that is news. (Android takes
    /// it as the same until then.)
    pub fn feel(&mut self) {
        if let Service::Sensors { on: true, last } = &mut self.service {
            let now = crate::input::acceleration();
            if *last != Some(now) {
                *last = Some(now);
                let s = format!("acceleration:{:.3}:{:.3}:{:.3}", now[0], now[1], now[2]);
                self.output.extend(format!("{:04x}{s}", s.len()).bytes());
            }
        }
    }

    /// Is this for [`crate::linuxvm`]?
    fn vm(&self) -> bool {
        self.host.borrow().shared.borrow().area.is_some()
    }

    pub fn readable(&self) -> bool {
        !self.output.is_empty()
    }

    /// The guest has closed it, everywhere.
    pub fn close(&mut self) {
        if let (Service::Refcount, Some(id)) = (&self.service, self.input.first_chunk()) {
            let (h, id) = (&mut *self.host.borrow_mut(), u32::from_le_bytes(*id));
            h.ended.push(id);
            // What is on show, or drawn to, has to wait.
            let (wait, done): (Vec<u32>, Vec<u32>) = std::mem::take(&mut h.ended).into_iter().partition(|id| h.posted == Some(*id) || h.surfaces.values().any(|b| b == id));
            h.ended = wait;
            if std::env::var_os("HF_GPU").is_some() {
                eprintln!("[gpu] {} color buffers, {} of them in use though ended, {} textures kept", h.buffers.len(), h.ended.len(), crate::gles::kept(h));
            }
            for id in done {
                if let Some(b) = h.buffers.remove(&id) {
                    crate::gles::delete_texture(h, b.tex);
                }
            }
        }
    }

    /// Bytes waiting to be read: changes whenever readiness may have.
    pub fn replied(&self) -> u64 {
        self.output.len() as u64
    }

    fn serve(&mut self) {
        match self.service {
            Service::Unconnected => {}
            // (Kept until the end: the buffer's name.)
            Service::Refcount => self.input.truncate(4),
            Service::Silent => self.input.clear(),
            Service::Sensors { ref mut on, ref mut last } => {
                let vm = self.host.borrow().shared.borrow().area.is_some();
                while let Some(msg) = qemud_message(&mut self.input) {
                    // list-sensors: the mask of sensors present. Commands
                    // (set-delay, set:<sensor>:<on>, time:<ns>) need no answer.
                    if msg == b"list-sensors" {
                        let reply = if vm { b"1" } else { b"0" }; // (1: acceleration)
                        self.output.extend(format!("{:04x}", reply.len()).bytes());
                        self.output.extend(reply);
                    } else if let Some(to) = msg.strip_prefix(b"set:acceleration:") {
                        (*on, *last) = (to == b"1", None);
                    }
                }
            }
            Service::Properties => {
                while let Some(msg) = qemud_message(&mut self.input) {
                    if msg == b"list" {
                        // (An empty one ends the list.)
                        let density = format!("qemu.sf.lcd_density={}", crate::device::current().dpi);
                        for p in [&density, "\0"] {
                            self.output.extend(format!("{:04x}{p}", p.len()).bytes());
                        }
                    }
                }
            }
            Service::Misc => {
                while let Some(n) = self.input.first_chunk::<4>().map(|n| u32::from_le_bytes(*n) as usize) {
                    if self.input.len() < 4 + n {
                        break;
                    }
                    let msg: Vec<u8> = self.input.drain(..4 + n).skip(4).collect();
                    if msg.starts_with(b"bootcomplete") {
                        self.host.borrow_mut().started = true;
                    }
                    self.output.extend(b"\x03\0\0\0OK\0");
                }
            }
            Service::ProcessPipe => {
                while self.input.len() >= 4 {
                    self.input.drain(..4);
                    let mut h = self.host.borrow_mut();
                    h.next_puid += 1;
                    let puid = h.next_puid;
                    if crate::vk::on() {
                        self.alive = Some(crate::vk::App::new(puid));
                    }
                    self.output.extend(puid.to_le_bytes());
                }
            }
            Service::Gles { ref mut flags } => {
                if !*flags {
                    if self.input.len() < 4 {
                        return;
                    }
                    self.input.drain(..4);
                    *flags = true;
                }
                let mut at = 0;
                while self.input.len() - at >= 8 {
                    let op = u32::from_le_bytes(self.input[at..at + 4].try_into().unwrap());
                    let size = u32::from_le_bytes(self.input[at + 4..at + 8].try_into().unwrap()) as usize;
                    if size < 8 {
                        // A broken stream: drop it.
                        self.input.clear();
                        return;
                    }
                    if self.input.len() - at < size {
                        break;
                    }
                    if !self.output.is_empty() && std::env::var_os("HF_GPU").is_some() {
                        eprintln!("[gpu] {} reply bytes unread before opcode {op}", self.output.len());
                    }
                    if op >= crate::vk::FIRST {
                        if let (None, Some(a)) = (&self.vulkan, &self.answer) {
                            self.vulkan = Some(crate::vk::Client::new(self.app, a.clone()));
                        }
                        if let Some(v) = &self.vulkan {
                            v.send(self.input[at..at + size].to_vec());
                        }
                        at += size;
                        continue;
                    }
                    let body = self.input[at + 8..at + size].to_vec();
                    at += size;
                    if let (10033, Some(id)) = (op, body.first_chunk()) {
                        self.app = u64::from_le_bytes(*id);
                    }
                    let mut h = self.host.borrow_mut();
                    let begun = h.meter.on.then(std::time::Instant::now);
                    let reply = call(&mut h, &mut self.cur, op, &body);
                    if let Some(t) = begun {
                        h.meter.add(op, t.elapsed());
                    }
                    drop(h);
                    self.output.extend(reply);
                }
                self.input.drain(..at);
            }
        }
    }
}

/// The next complete qemud message in `input` (a 4-hex-digit length,
/// then the bytes), removed from it.
fn qemud_message(input: &mut Vec<u8>) -> Option<Vec<u8>> {
    let len = usize::from_str_radix(std::str::from_utf8(input.get(..4)?).ok()?, 16).ok()?;
    if input.len() < 4 + len {
        return None;
    }
    let msg = input[4..4 + len].to_vec();
    input.drain(..4 + len);
    Some(msg)
}

/// `/dev/goldfish_address_space`: blocks of memory shared between the
/// guest and the host, allocated by ioctl and mapped through the file at
/// their offset (the graphics mapper's host-memory allocator uses it).
///
/// This is one open of it; the blocks last as long as it or a mapping does.
pub struct AddrSpace {
    /// Offset -> its memory.
    blocks: BTreeMap<u64, crate::memory::ShmRef>,
    all: Rc<RefCell<Shared>>,
}

/// Every block there is, whoever opened the device: calls that end in `DMA`
/// name memory by its "physical" address, [`PHYS_BASE`] + offset.
#[derive(Default)]
pub struct Shared {
    blocks: BTreeMap<u64, std::rc::Weak<RefCell<crate::memory::Shm>>>,
    next: u64,
    /// All of it instead is this memory of the program, by address and
    /// length (see `linuxvm::goldfish`).
    pub area: Option<(usize, usize)>,
}

pub const PHYS_BASE: u64 = 1 << 32;

impl Shared {
    fn find(&self, phys: u64) -> Option<(crate::memory::ShmRef, usize)> {
        let off = phys.checked_sub(PHYS_BASE)?;
        let (&start, b) = self.blocks.range(..=off).next_back()?;
        let b = b.upgrade()?;
        let at = (off - start) as usize;
        let inside = at < b.borrow().len();
        inside.then_some((b, at))
    }

    /// Where in the area `phys` is, and how many of `len` bytes are in it.
    fn in_area(&self, phys: u64, len: usize) -> Option<(usize, usize)> {
        let (base, size) = self.area?;
        let off = phys.checked_sub(PHYS_BASE)? as usize;
        (off < size).then(|| (base + off, len.min(size - off)))
    }

    /// Copy `data` to `phys` (what fits in the block).
    fn write(&self, phys: u64, data: &[u8]) {
        if let Some((p, n)) = self.in_area(phys, data.len()) {
            // SAFETY: inside the area, which is never given back.
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), p as *mut u8, n) };
            return;
        }
        if let Some((b, at)) = self.find(phys) {
            let mut b = b.borrow_mut();
            let n = data.len().min(b.len() - at);
            b.write_at(at, &data[..n]);
        }
    }

    fn read(&self, phys: u64, len: usize) -> Vec<u8> {
        if let Some((p, n)) = self.in_area(phys, len) {
            let mut v = vec![0; n];
            // SAFETY: as in `write`.
            unsafe { std::ptr::copy_nonoverlapping(p as *const u8, v.as_mut_ptr(), n) };
            return v;
        }
        let Some((b, at)) = self.find(phys) else { return Vec::new() };
        let b = b.borrow();
        let mut v = vec![0; len.min(b.len() - at)];
        b.read_at(at, &mut v);
        v
    }
}

pub type AddrSpaceRef = Rc<RefCell<AddrSpace>>;

impl AddrSpace {
    pub fn new(all: Rc<RefCell<Shared>>) -> AddrSpaceRef {
        Rc::new(RefCell::new(AddrSpace { blocks: BTreeMap::new(), all }))
    }

    /// ALLOCATE_BLOCK: a new block's offset.
    pub fn allocate(&mut self, size: u64) -> u64 {
        let off = {
            let mut all = self.all.borrow_mut();
            all.blocks.retain(|_, b| b.strong_count() > 0);
            let off = all.next;
            all.next += size.div_ceil(4096).max(1) * 4096;
            off
        };
        self.claim(off, size);
        off
    }

    /// CLAIM_SHARED: the block at `off`, whoever allocated it.
    pub fn claim(&mut self, off: u64, size: u64) {
        let mut all = self.all.borrow_mut();
        let old = all.blocks.get(&off).and_then(std::rc::Weak::upgrade);
        let b = old.unwrap_or_else(|| {
            let b = crate::memory::Shm::new(size as usize, "goldfish_address_space");
            all.blocks.insert(off, Rc::downgrade(&b));
            b
        });
        self.blocks.insert(off, b);
    }

    /// DEALLOCATE_BLOCK, UNCLAIM_SHARED.
    pub fn release(&mut self, off: u64) {
        self.blocks.remove(&off);
    }

    /// The block holding `off`, and where in it `off` is.
    pub fn block(&self, off: u64) -> Option<(crate::memory::ShmRef, u64)> {
        let (&start, b) = self.blocks.range(..=off).next_back()?;
        (off - start < b.borrow().len().max(1) as u64).then(|| (b.clone(), off - start))
    }
}

/// A decoded argument.
pub(crate) enum Arg {
    Val(u64),
    In(Vec<u8>),
    /// An output buffer's length.
    Out(usize),
    /// A buffer read and written back.
    Both(Vec<u8>),
}

impl Arg {
    pub(crate) fn v(&self) -> u64 {
        match self {
            Arg::Val(v) => *v,
            _ => 0,
        }
    }
    fn u(&self) -> u32 {
        self.v() as u32
    }
}

/// renderControl calls: (opcode, name, arguments, return size).
/// Arguments: `i` 4-byte value, `l` 8-byte value, `I` input buffer,
/// `O` output buffer.
const RC: &[(u32, &str, &str, usize)] = &[
    (10000, "rcGetRendererVersion", "", 4),
    (10001, "rcGetEGLVersion", "OO", 4),
    (10002, "rcQueryEGLString", "iOi", 4),
    (10003, "rcGetGLString", "iOi", 4),
    (10004, "rcGetNumConfigs", "O", 4),
    (10005, "rcGetConfigs", "iO", 4),
    (10006, "rcChooseConfig", "IiOi", 4),
    (10007, "rcGetFBParam", "i", 4),
    (10008, "rcCreateContext", "iii", 4),
    (10009, "rcDestroyContext", "i", 0),
    (10010, "rcCreateWindowSurface", "iii", 4),
    (10011, "rcDestroyWindowSurface", "i", 0),
    (10012, "rcCreateColorBuffer", "iii", 4),
    (10013, "rcOpenColorBuffer", "i", 0),
    (10014, "rcCloseColorBuffer", "i", 0),
    (10015, "rcSetWindowColorBuffer", "ii", 0),
    (10016, "rcFlushWindowColorBuffer", "i", 4),
    (10017, "rcMakeCurrent", "iii", 4),
    (10018, "rcFBPost", "i", 0),
    (10019, "rcFBSetSwapInterval", "i", 0),
    (10020, "rcBindTexture", "i", 0),
    (10021, "rcBindRenderbuffer", "i", 0),
    (10022, "rcColorBufferCacheFlush", "iii", 4),
    (10023, "rcReadColorBuffer", "iiiiiiiO", 0),
    (10024, "rcUpdateColorBuffer", "iiiiiiiI", 4),
    (10025, "rcOpenColorBuffer2", "i", 4),
    (10026, "rcCreateClientImage", "iii", 4),
    (10027, "rcDestroyClientImage", "i", 4),
    (10028, "rcSelectChecksumHelper", "ii", 0),
    (10029, "rcCreateSyncKHR", "iIiiOO", 0),
    (10030, "rcClientWaitSyncKHR", "lil", 4),
    (10031, "rcFlushWindowColorBufferAsync", "i", 0),
    (10032, "rcDestroySyncKHR", "l", 4),
    (10033, "rcSetPuid", "l", 0),
    (10034, "rcUpdateColorBufferDMA", "iiiiiiili", 4),
    (10035, "rcCreateColorBufferDMA", "iiii", 4),
    (10036, "rcWaitSyncKHR", "li", 0),
    (10037, "rcCompose", "iI", 4),
    (10038, "rcCreateDisplay", "O", 4),
    (10039, "rcDestroyDisplay", "i", 4),
    (10040, "rcSetDisplayColorBuffer", "ii", 4),
    (10041, "rcGetDisplayColorBuffer", "iO", 4),
    (10042, "rcGetColorBufferDisplay", "iO", 4),
    (10043, "rcGetDisplayPose", "iOOOO", 4),
    (10044, "rcSetDisplayPose", "iiiii", 4),
    (10045, "rcSetColorBufferVulkanMode", "ii", 4),
    (10046, "rcReadColorBufferYUV", "iiiiiOi", 0),
    (10047, "rcIsSyncSignaled", "l", 4),
    (10048, "rcCreateColorBufferWithHandle", "iiii", 0),
    (10049, "rcCreateBuffer", "i", 4),
    (10050, "rcCloseBuffer", "i", 0),
    (10051, "rcSetColorBufferVulkanMode2", "iii", 4),
    (10052, "rcMapGpaToBufferHandle", "il", 4),
    (10053, "rcCreateBuffer2", "li", 4),
    (10054, "rcMapGpaToBufferHandle2", "ill", 4),
    (10055, "rcFlushWindowColorBufferAsyncWithFrameNumber", "ii", 0),
    (10056, "rcSetTracingForPuid", "lil", 0),
    (10057, "rcMakeCurrentAsync", "iii", 0),
    (10058, "rcComposeAsync", "iI", 0),
    (10059, "rcDestroySyncKHRAsync", "l", 0),
    (10060, "rcComposeWithoutPost", "iI", 4),
    (10061, "rcComposeAsyncWithoutPost", "iI", 0),
    (10062, "rcCreateDisplayById", "i", 4),
    (10063, "rcSetDisplayPoseDpi", "iiiiii", 4),
    (10064, "rcReadColorBufferDMA", "iiiiiiili", 4),
    (10065, "rcGetFBDisplayConfigsCount", "", 4),
    (10066, "rcGetFBDisplayConfigsParam", "ii", 4),
    (10067, "rcGetFBDisplayActiveConfig", "", 4),
    (10068, "rcSetProcessMetadata", "IIi", 0),
    (10069, "rcGetHostExtensionsString", "iO", 4),
];

/// Decode one call and produce the guest's answer.
fn call(h: &mut Host, cur: &mut crate::gles::Cur, op: u32, body: &[u8]) -> Vec<u8> {
    let entry = if op >= 10000 { RC.iter().find(|e| e.0 == op) } else { gles_entry(op) };
    let Some(&(_, name, spec, ret_size)) = entry else {
        let n = h.unknown.entry(op).or_insert(0);
        *n += 1;
        if *n == 1 && std::env::var_os("HF_GPU").is_some() {
            eprintln!("[gpu] opcode {op} not decoded yet ({} bytes)", body.len());
        }
        return Vec::new();
    };
    let mut args = Vec::new();
    let mut at = 0;
    let take = |at: &mut usize, n: usize| -> u64 {
        let mut b = [0u8; 8];
        let end = (*at + n).min(body.len());
        if *at < end {
            b[..end - *at].copy_from_slice(&body[*at..end]);
        }
        *at += n;
        u64::from_le_bytes(b)
    };
    for c in spec.chars() {
        args.push(match c {
            'i' | 'f' => Arg::Val(take(&mut at, 4)),
            'l' => Arg::Val(take(&mut at, 8)),
            'b' => Arg::Val(take(&mut at, 1)),
            'h' => Arg::Val(take(&mut at, 2)),
            'I' | 'B' => {
                let n = take(&mut at, 4) as usize;
                let end = (at + n).min(body.len());
                let v = body.get(at..end).unwrap_or(&[]).to_vec();
                at += n;
                if c == 'B' {
                    Arg::Both(v)
                } else {
                    Arg::In(v)
                }
            }
            _ => Arg::Out(take(&mut at, 4) as usize),
        });
    }
    if at != body.len() && std::env::var_os("HF_GPU").is_some() {
        eprintln!("[gpu] {name}: spec {spec:?} reads {at} of {} argument bytes", body.len());
    }
    *h.calls.entry(name).or_insert(0) += 1;
    let t0 = crate::hv::stats::on().then(std::time::Instant::now);
    let (outs, ret) = if op >= 10000 {
        if std::env::var_os("HF_GPU").is_some() {
            let vals: Vec<String> = args.iter().filter_map(|a| if let Arg::Val(v) = a { Some(format!("{v:#x}")) } else { None }).collect();
            eprintln!("[gpu] {name}({})", vals.join(", "));
        }
        rc(h, cur, op, &args)
    } else {
        let (o, r) = crate::gles::call(h, *cur, name, spec, &mut args);
        (o, r as i64)
    };
    if let Some(t0) = t0 {
        crate::hv::stats::add_op(name, "gl", t0.elapsed().as_nanos() as u64);
    }
    let mut reply = Vec::new();
    let mut outs = outs.into_iter();
    for a in &args {
        let n = match a {
            Arg::Out(n) => *n,
            Arg::Both(b) => b.len(),
            _ => continue,
        };
        let mut b = outs.next().unwrap_or_default();
        b.resize(n, 0);
        reply.extend(b);
    }
    reply.extend(&ret.to_le_bytes()[..ret_size]);
    reply
}

fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// A string answer under the "negative size means: give me this much"
/// convention of rcQueryEGLString/rcGetGLString/rcGetHostExtensionsString.
fn string_answer(s: &str, room: u64) -> (Vec<Vec<u8>>, i64) {
    let mut b = s.as_bytes().to_vec();
    b.push(0);
    let n = b.len() as i64;
    if (room as i64) < n {
        return (vec![Vec::new()], -n);
    }
    (vec![b], n)
}

/// The EGL configs offered: attribute ids, then one row per config.
const CONFIG_ATTRS: [u32; 15] = [
    0x3028, // EGL_CONFIG_ID
    0x3024, // EGL_RED_SIZE
    0x3023, // EGL_GREEN_SIZE
    0x3022, // EGL_BLUE_SIZE
    0x3021, // EGL_ALPHA_SIZE
    0x3020, // EGL_BUFFER_SIZE
    0x3025, // EGL_DEPTH_SIZE
    0x3026, // EGL_STENCIL_SIZE
    0x3033, // EGL_SURFACE_TYPE
    0x3040, // EGL_RENDERABLE_TYPE
    0x3042, // EGL_CONFORMANT
    0x302E, // EGL_NATIVE_VISUAL_ID
    0x3027, // EGL_CONFIG_CAVEAT
    0x3142, // EGL_RECORDABLE_ANDROID
    0x3147, // EGL_FRAMEBUFFER_TARGET_ANDROID
];

fn configs() -> Vec<[u32; 15]> {
    const ES: u32 = 0x1 | 0x4 | 0x40; // ES1, ES2, ES3
    const WIN_PBUF: u32 = 0x4 | 0x1;
    const NONE: u32 = 0x3038;
    // (r, g, b, a, depth, stencil, visual)
    let shapes = [(8, 8, 8, 8, 24, 8, 1), (8, 8, 8, 8, 0, 0, 1), (8, 8, 8, 0, 24, 8, 2), (8, 8, 8, 0, 0, 0, 2), (5, 6, 5, 0, 0, 0, 4), (5, 6, 5, 0, 16, 0, 4)];
    shapes
        .iter()
        .enumerate()
        .map(|(i, &(r, g, b, a, d, s, vis))| [i as u32 + 1, r, g, b, a, r + g + b + a, d, s, WIN_PBUF, ES, ES, vis, NONE, 1, 1])
        .collect()
}

/// EGL_CONFIG_ID, the sizes and the bit masks are matched as EGL does:
/// sizes at least, masks containing, the rest exactly.
fn choose(attribs: &[u8]) -> Vec<u32> {
    let words: Vec<u32> = attribs.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect();
    configs()
        .iter()
        .enumerate()
        .filter(|(_, row)| {
            words.as_chunks::<2>().0.iter().take_while(|p| p[0] != 0x3038).all(|p| {
                let (attr, want) = (p[0], p[1]);
                if want == EGL_DONT_CARE {
                    return true;
                }
                match CONFIG_ATTRS.iter().position(|&a| a == attr) {
                    Some(k) => match attr {
                        0x3020..=0x3026 => row[k] >= want,
                        0x3033 | 0x3040 | 0x3042 => row[k] & want == want,
                        _ => row[k] == want,
                    },
                    None => true,
                }
            })
        })
        .map(|(i, _)| i as u32)
        .collect()
}

/// Decode a `ComposeDevice` (v1: version, target, count; v2: version,
/// display, target, count) and its 56-byte layers, and compose them.
fn compose(h: &mut Host, b: &[u8], post: bool) {
    let u = |k: usize| b.get(k..k + 4).map_or(0, |s| u32::from_le_bytes(s.try_into().unwrap()));
    let (target, count, at) = if u(0) >= 2 { (u(8), u(12), 16) } else { (u(4), u(8), 12) };
    let mut layers = Vec::new();
    for k in 0..count as usize {
        let o = at + 56 * k;
        if o + 56 > b.len() {
            break;
        }
        let f = |k: usize| f32::from_bits(u(o + k));
        let cb = u(o);
        let (tex, size) = h.buffers.get(&cb).map_or((0, (0, 0)), |c| (c.tex, (c.width, c.height)));
        layers.push(crate::gles::Layer {
            tex,
            size,
            mode: u(o + 4) as i32,
            frame: [u(o + 8) as i32, u(o + 12) as i32, u(o + 16) as i32, u(o + 20) as i32],
            crop: [f(24), f(28), f(32), f(36)],
            blend: u(o + 40) as i32,
            alpha: f(44),
            color: [b[o + 48], b[o + 49], b[o + 50], b[o + 51]],
            transform: u(o + 52) as i32,
        });
    }
    let Some((tex, w, hh)) = h.buffers.get(&target).map(|c| (c.tex, c.width, c.height)) else { return };
    crate::gles::compose(h, tex, (w, hh), &layers);
    if post {
        h.posted = Some(target);
        h.frames += 1;
        crate::gles::post(h, tex, w, hh);
    }
}

/// The GLES call with this opcode.
fn gles_entry(op: u32) -> Option<&'static (u32, &'static str, &'static str, usize)> {
    let t = crate::gles_table::GLES;
    t.binary_search_by_key(&op, |e| e.0).ok().map(|k| &t[k])
}

fn rc(h: &mut Host, cur: &mut crate::gles::Cur, op: u32, a: &[Arg]) -> (Vec<Vec<u8>>, i64) {
    let none = (Vec::new(), 0);
    match op {
        10000 => (vec![], 1),
        10001 => (vec![1u32.to_le_bytes().to_vec(), 4u32.to_le_bytes().to_vec()], 1),
        10002 => {
            let s = match a[0].u() {
                0x3053 => "HyperFluid",
                0x3054 => "1.4 HyperFluid",
                0x3055 => "EGL_KHR_image_base EGL_KHR_gl_texture_2D_image EGL_KHR_fence_sync EGL_ANDROID_native_fence_sync",
                0x308D => "OpenGL_ES",
                _ => "",
            };
            string_answer(s, a[2].v())
        }
        10003 => {
            let s = match a[0].u() {
                0x1F00 => "HyperFluid",
                0x1F01 => "HyperFluid host renderer",
                0x1F02 => "OpenGL ES 3.0",
                0x1F03 if crate::vk::on() => return string_answer(&format!("{GL_EXTENSIONS}{}", crate::vk::FEATURES), a[1].v()),
                0x1F03 => GL_EXTENSIONS,
                0x8B8C => "OpenGL ES GLSL ES 3.00",
                _ => "",
            };
            string_answer(s, a[2].v())
        }
        10004 => (vec![(CONFIG_ATTRS.len() as u32).to_le_bytes().to_vec()], configs().len() as i64),
        10005 => {
            let mut v = CONFIG_ATTRS.to_vec();
            for row in configs() {
                v.extend(row);
            }
            if (a[0].v() as usize) < v.len() * 4 {
                return (vec![Vec::new()], -1);
            }
            (vec![u32s(&v)], configs().len() as i64)
        }
        10006 => {
            let found = match &a[0] {
                Arg::In(b) => choose(b),
                _ => Vec::new(),
            };
            let room = a[3].v() as usize;
            let n = found.len().min(if let Arg::Out(0) = a[2] { found.len() } else { room });
            (vec![u32s(&found[..n.min(found.len())])], n as i64)
        }
        10007 => {
            let v = match a[0].u() {
                1 => crate::device::current().width,
                2 => crate::device::current().height,
                3 | 4 => crate::device::current().dpi,
                5 => crate::device::rate(),
                6 | 7 => 1,
                _ => 0,
            };
            (vec![], v as i64)
        }
        10008 => {
            let id = h.id();
            h.contexts.insert(id, a[0].u());
            crate::gles::create_context(h, id);
            (vec![], id as i64)
        }
        10009 => {
            h.contexts.remove(&a[0].u());
            crate::gles::destroy_context(h, a[0].u());
            none
        }
        10010 => {
            let id = h.id();
            h.surfaces.insert(id, 0);
            (vec![], id as i64)
        }
        10011 => {
            crate::gles::destroy_surface(h, a[0].u());
            h.surfaces.remove(&a[0].u());
            none
        }
        10012 | 10035 => (vec![], h.create_buffer(a[0].u(), a[1].u(), a[2].u()) as i64),
        10048 => {
            let id = a[3].u();
            h.add_buffer(id, a[0].u(), a[1].u(), a[2].u());
            h.next_id = h.next_id.max(id);
            none
        }
        10013 | 10025 => {
            let ok = h.buffers.get_mut(&a[0].u()).map(|b| b.refs += 1).is_some();
            (vec![], if ok { 0 } else { -1 })
        }
        10014 => {
            let id = a[0].u();
            if let Some(b) = h.buffers.get_mut(&id) {
                b.refs = b.refs.saturating_sub(1);
                if b.refs == 0 {
                    let tex = b.tex;
                    h.buffers.remove(&id);
                    crate::gles::delete_texture(h, tex);
                }
            }
            none
        }
        10015 => {
            h.surfaces.insert(a[0].u(), a[1].u());
            none
        }
        10016 | 10031 | 10055 => {
            crate::gles::flush_surface(h, a[0].u());
            (vec![], 0)
        }
        10017 => {
            *cur = crate::gles::Cur { ctx: a[0].u(), draw: a[1].u(), read: a[2].u() };
            crate::gles::make_current(h, *cur);
            (vec![], 1)
        }
        10018 => {
            h.posted = Some(a[0].u());
            h.frames += 1;
            if let Some(b) = h.buffers.get(&a[0].u()) {
                let (t, w, hh) = (b.tex, b.width, b.height);
                crate::gles::post(h, t, w, hh);
            }
            none
        }
        10020 | 10021 => {
            if let Some(t) = h.buffers.get(&a[0].u()).map(|b| b.tex) {
                crate::gles::bind_color_buffer(h, *cur, t, op == 10021);
            }
            none
        }
        10034 | 10064 => {
            // The same calls, with the pixels at a physical address (and
            // its size).
            let (phys, len) = (a[7].v(), (a[8].u() as usize).min(256 << 20));
            let mut args: Vec<Arg> = a[..7].iter().map(|v| Arg::Val(v.v())).collect();
            let shared = h.shared.clone();
            if op == 10034 {
                args.push(Arg::In(shared.borrow().read(phys, len)));
                return rc(h, cur, 10024, &args);
            }
            args.push(Arg::Out(len));
            let (px, _) = rc(h, cur, 10023, &args);
            shared.borrow().write(phys, &px[0]);
            (vec![], 0)
        }
        10023 => {
            // Read pixels back (RGBA rows of the requested rectangle).
            let (id, x, y, w, hh) = (a[0].u(), a[1].u() as usize, a[2].u() as usize, a[3].u() as usize, a[4].u() as usize);
            let tex = h.buffers.get(&id).map_or(0, |b| b.tex);
            let len = if let Arg::Out(n) = a[7] { n } else { 0 };
            if let Some(px) = crate::gles::read(h, tex, x as u32, y as u32, w as u32, hh as u32, a[5].u(), a[6].u(), len) {
                return (vec![px], 0);
            }
            let mut out = Vec::new();
            if let Some(b) = h.buffers.get(&id) {
                for row in y..(y + hh).min(b.height as usize) {
                    let s = (row * b.width as usize + x) * 4;
                    let e = (s + w * 4).min(b.pixels.len());
                    out.extend_from_slice(b.pixels.get(s..e).unwrap_or(&[]));
                }
            }
            (vec![out], 0)
        }
        10024 => {
            // Write pixels (RGBA: 4 bytes each; other formats are kept as given).
            let (id, x, y, w, hh) = (a[0].u(), a[1].u() as usize, a[2].u() as usize, a[3].u() as usize, a[4].u() as usize);
            let tex = h.buffers.get(&id).map_or(0, |b| b.tex);
            if tex != 0 {
                if let Arg::In(px) = &a[7] {
                    crate::gles::update(h, tex, x as u32, y as u32, w as u32, hh as u32, a[5].u(), a[6].u(), px);
                }
                return (vec![], 0);
            }
            if let (Some(b), Arg::In(px)) = (h.buffers.get_mut(&id), &a[7]) {
                let bw = b.width as usize;
                for row in 0..hh.min((b.height as usize).saturating_sub(y)) {
                    let src = px.get(row * w * 4..(row + 1) * w * 4).unwrap_or(&[]);
                    let d = ((y + row) * bw + x) * 4;
                    let n = src.len().min(b.pixels.len().saturating_sub(d));
                    b.pixels[d..d + n].copy_from_slice(&src[..n]);
                }
            }
            (vec![], 0)
        }
        10037 | 10058 | 10060 | 10061 => {
            // rcCompose (and its async / without-post forms): layers into a
            // target color buffer, then (rcCompose, rcComposeAsync) posted.
            if let Arg::In(b) = &a[1] {
                compose(h, b, matches!(op, 10037 | 10058));
            }
            (vec![], 0)
        }
        10026 => {
            let id = h.id();
            // EGL_GL_TEXTURE_2D_KHR: browsers show pages this way.
            if a[1].u() == 0x30B1 {
                crate::gles::create_image(h, id, a[2].u());
            }
            (vec![], id as i64)
        }
        10027 => {
            crate::gles::destroy_image(h, a[0].u());
            (vec![], 1)
        }
        10029 => {
            let s = h.id() as u64;
            (vec![s.to_le_bytes().to_vec(), s.to_le_bytes().to_vec()], 0)
        }
        10030 => (vec![], 0x30F6), // EGL_CONDITION_SATISFIED_KHR
        10032 | 10047 => (vec![], 1),
        10038 => (vec![1u32.to_le_bytes().to_vec()], 0),
        10041 => (vec![h.posted.unwrap_or(0).to_le_bytes().to_vec()], 0),
        10042 => (vec![0u32.to_le_bytes().to_vec()], 0),
        10043 => (vec![0u32.to_le_bytes().to_vec(), 0u32.to_le_bytes().to_vec(), crate::device::current().width.to_le_bytes().to_vec(), crate::device::current().height.to_le_bytes().to_vec()], 0),
        10049 | 10053 => (vec![], h.id() as i64),
        10065 => (vec![], 1),
        10066 => {
            let v = match a[1].u() {
                1 => crate::device::current().width,
                2 => crate::device::current().height,
                3 | 4 => crate::device::current().dpi,
                5 => crate::device::rate(),
                _ => 0,
            };
            (vec![], v as i64)
        }
        // The host features the guest driver may use: OpenGL ES up to 3.0.
        10069 if crate::vk::on() => string_answer(&format!("{HOST_FEATURES}{}", crate::vk::FEATURES), a[0].v()),
        10069 => string_answer(HOST_FEATURES, a[0].v()),
        _ => none,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_a_touch() {
        let t = std::time::Instant::now();
        let at = |ms| t + std::time::Duration::from_millis(ms);
        let mut m = Meter { on: true, ..Default::default() };
        assert_eq!(m.touched(at(0), 5), None);
        assert_eq!(m.touched(at(16), 5), None); // (the same one)
        assert_eq!(m.answered(at(40), 6, false), None);
        assert_eq!(m.answered(at(1000), 25, false).unwrap(), "[stats] touch answered after 40 ms, 20 frames in 1000 ms");
        // One that nothing came of, until the next.
        assert_eq!(m.touched(at(2000), 25), None);
        assert_eq!(m.answered(at(3500), 25, false), None);
        assert_eq!(m.touched(at(4000), 25).unwrap(), "[stats] touch not answered, 0 frames in 2000 ms");
    }

    fn rc_call(c: &ConnRef, op: u32, args: &[u8]) -> Vec<u8> {
        let mut m = op.to_le_bytes().to_vec();
        m.extend(((8 + args.len()) as u32).to_le_bytes());
        m.extend(args);
        c.borrow_mut().write(&m).unwrap();
        let mut out = vec![0; 4096];
        let n = c.borrow_mut().read(&mut out).unwrap_or(0);
        out.truncate(n);
        out
    }

    #[test]
    fn process_pipe_and_render_control() {
        let _one = crate::gles::TEST_GL.lock().unwrap_or_else(|e| e.into_inner());
        let host: HostRef = Default::default();
        let p = Conn::new(host.clone());
        assert!(p.borrow_mut().write(b"pipe:nosuch\0").is_err());
        let p = Conn::new(host.clone());
        p.borrow_mut().write(b"pipe:multidisplay\0").unwrap();
        p.borrow_mut().write(b"abc").unwrap();
        assert!(!p.borrow().readable());
        let p = Conn::new(host.clone());
        p.borrow_mut().write(b"pipe:GLProcessPipe\0").unwrap();
        p.borrow_mut().write(&100u32.to_le_bytes()).unwrap();
        let mut b = [0u8; 8];
        assert_eq!(p.borrow_mut().read(&mut b), Ok(8));
        assert_eq!(u64::from_le_bytes(b), 1);

        let c = Conn::new(host.clone());
        c.borrow_mut().write(b"pipe:opengles\0").unwrap();
        c.borrow_mut().write(&0u32.to_le_bytes()).unwrap();
        // rcGetEGLVersion(&major, &minor): two out buffers, then EGL_TRUE.
        let r = rc_call(&c, 10001, &[4, 0, 0, 0, 4, 0, 0, 0]);
        assert_eq!(r, [1, 0, 0, 0, 4, 0, 0, 0, 1, 0, 0, 0]);
        // rcGetGLString(GL_VENDOR, NULL, 0): asks for the size first.
        let mut args = 0x1F00u32.to_le_bytes().to_vec();
        args.extend([0; 8]);
        let r = rc_call(&c, 10003, &args);
        assert_eq!(i32::from_le_bytes(r[..4].try_into().unwrap()), -11);
        // A color buffer: write a pixel, read it back, post it.
        let mut args = u32s(&[2, 2, 0x1908]);
        let id = u32::from_le_bytes(rc_call(&c, 10012, &args)[..4].try_into().unwrap());
        args = u32s(&[id, 1, 1, 1, 1, 0x1908, 0x1401, 4]);
        args.extend([9, 8, 7, 6]);
        rc_call(&c, 10024, &args);
        let r = rc_call(&c, 10023, &u32s(&[id, 0, 0, 2, 2, 0x1908, 0x1401, 16]));
        assert_eq!(&r[12..16], &[9, 8, 7, 6]);
        rc_call(&c, 10018, &u32s(&[id]));
        assert_eq!((host.borrow().posted, host.borrow().frames), (Some(id), 1));
        // The same buffer by physical address: read all, write one pixel.
        let space = AddrSpace::new(host.borrow().shared.clone());
        space.borrow_mut().allocate(4096);
        let off = space.borrow_mut().allocate(100);
        let dma = |v: &[u32], at: u64, len: u32| [u32s(v), (PHYS_BASE + off + at).to_le_bytes().to_vec(), u32s(&[len, 0])].concat();
        assert_eq!(rc_call(&c, 10064, &dma(&[id, 0, 0, 2, 2, 0x1908, 0x1401], 4, 16)), [0; 4]);
        let mem = space.borrow().block(off).unwrap().0;
        let mut b = [0; 20];
        mem.borrow().read_at(0, &mut b);
        assert_eq!(b[16..], [9, 8, 7, 6]);
        rc_call(&c, 10034, &dma(&[id, 0, 0, 1, 1, 0x1908, 0x1401], 16, 4));
        let r = rc_call(&c, 10023, &u32s(&[id, 0, 0, 1, 1, 0x1908, 0x1401, 4]));
        assert_eq!(&r[..4], &[9, 8, 7, 6]);
        // rcChooseConfig(RGBA 8888 with depth): matches the first config.
        let mut args = 16u32.to_le_bytes().to_vec();
        args.extend(u32s(&[0x3021, 8, 0x3038, 0, 16, 4, 1]));
        let r = rc_call(&c, 10006, &args);
        assert_eq!(r, [0, 0, 0, 0, 1, 0, 0, 0]);
    }
}
