//! The host side of Android's emulator graphics: the goldfish pipe device
//! (`/dev/goldfish_pipe_dprctd`) and the services behind it.
//!
//! A guest process opens the device and writes `pipe:<service>\0`; after
//! that the file is a byte stream to the host service:
//!
//! - `GLProcessPipe`: the guest writes a 4-byte confirmation (100) and reads
//!   back its 8-byte process id ("puid").
//! - `refcount`: gralloc names a color buffer it holds; the host keeps
//!   buffers until `rcCloseColorBuffer`, so this is accepted and dropped.
//! - `opengles`: the guest's GL driver (`libEGL_emulation`, gralloc,
//!   hwcomposer) writes a 4-byte client-flags word, then encoded calls.
//!   Each call is `opcode: u32, size: u32` (size counts the 8-byte header)
//!   and its arguments: 4- or 8-byte scalars, and for each pointer a 4-byte
//!   length, followed by the bytes for an input buffer. Once the call is
//!   decoded the host answers with each output buffer (at its length), then
//!   the return value. renderControl (`rc*`, opcodes 10000+) manages the
//!   host-side objects: EGL configs, contexts, surfaces, color buffers
//!   (whose pixels live here), syncs, and the posted frame.

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::cell::RefCell;

/// The display HyperFluid presents.
pub const WIDTH: u32 = 720;
pub const HEIGHT: u32 = 1280;
pub const DPI: u32 = 320;
pub const FPS: u32 = 60;

const EGL_DONT_CARE: u32 = u32::MAX;

/// The host features advertised to the guest driver (its extension string).
const HOST_FEATURES: &str = "ANDROID_EMU_gles_max_version_3_0 ";

/// Host-wide graphics state (shared by every process and connection).
#[derive(Default)]
pub struct Host {
    next_id: u32,
    next_puid: u64,
    /// Color buffers: id -> buffer.
    pub buffers: HashMap<u32, ColorBuffer>,
    /// Window surfaces: id -> the color buffer it draws to.
    surfaces: HashMap<u32, u32>,
    contexts: HashMap<u32, u32>,
    /// The color buffer last posted to the display, and how many posts.
    pub posted: Option<u32>,
    pub frames: u64,
    /// Calls decoded, by name (for `HF_GPU=1` and tests).
    pub calls: HashMap<&'static str, u64>,
    /// Opcodes HyperFluid does not decode yet (logged once each).
    unknown: HashMap<u32, u64>,
}

pub type HostRef = Rc<RefCell<Host>>;

/// A color buffer: an image the guest renders to, composes and posts.
pub struct ColorBuffer {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    /// RGBA, 4 bytes a pixel, rows top to bottom.
    pub pixels: Vec<u8>,
    refs: u32,
}

impl Host {
    fn id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }

    fn create_buffer(&mut self, width: u32, height: u32, format: u32) -> u32 {
        let id = self.id();
        let len = (width as usize).saturating_mul(height as usize).saturating_mul(4).min(64 << 20);
        self.buffers.insert(id, ColorBuffer { width, height, format, pixels: vec![0; len], refs: 1 });
        id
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
}

enum Service {
    /// Waiting for `pipe:<name>\0`.
    Unconnected,
    ProcessPipe,
    Refcount,
    /// `opengles`: has the client-flags word arrived?
    Gles { flags: bool },
}

pub type ConnRef = Rc<RefCell<Conn>>;

impl Conn {
    pub fn new(host: HostRef) -> ConnRef {
        Rc::new(RefCell::new(Conn { service: Service::Unconnected, input: Vec::new(), output: VecDeque::new(), host }))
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

    pub fn readable(&self) -> bool {
        !self.output.is_empty()
    }

    fn serve(&mut self) {
        match self.service {
            Service::Unconnected => {}
            Service::Refcount => self.input.clear(),
            Service::ProcessPipe => {
                while self.input.len() >= 4 {
                    self.input.drain(..4);
                    let mut h = self.host.borrow_mut();
                    h.next_puid += 1;
                    let puid = h.next_puid;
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
                    let body = self.input[at + 8..at + size].to_vec();
                    at += size;
                    let reply = call(&mut self.host.borrow_mut(), op, &body);
                    self.output.extend(reply);
                }
                self.input.drain(..at);
            }
        }
    }
}

/// A decoded argument.
enum Arg {
    Val(u64),
    In(Vec<u8>),
    /// An output buffer's length.
    Out(usize),
}

impl Arg {
    fn v(&self) -> u64 {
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
    (10029, "rcCreateSyncKHR", "iIiOO", 0),
    (10030, "rcClientWaitSyncKHR", "lil", 4),
    (10031, "rcFlushWindowColorBufferAsync", "i", 0),
    (10032, "rcDestroySyncKHR", "l", 4),
    (10033, "rcSetPuid", "l", 0),
    (10034, "rcUpdateColorBufferDMA", "iiiiiiiIi", 4),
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
    (10064, "rcReadColorBufferDMA", "iiiiiiiOi", 4),
    (10065, "rcGetFBDisplayConfigsCount", "", 4),
    (10066, "rcGetFBDisplayConfigsParam", "ii", 4),
    (10067, "rcGetFBDisplayActiveConfig", "", 4),
    (10068, "rcSetProcessMetadata", "IIi", 0),
    (10069, "rcGetHostExtensionsString", "iO", 4),
];

/// Decode one call and produce the guest's answer.
fn call(h: &mut Host, op: u32, body: &[u8]) -> Vec<u8> {
    let Some(&(_, name, spec, ret_size)) = RC.iter().find(|e| e.0 == op) else {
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
            'i' => Arg::Val(take(&mut at, 4)),
            'l' => Arg::Val(take(&mut at, 8)),
            'I' => {
                let n = take(&mut at, 4) as usize;
                let end = (at + n).min(body.len());
                let v = body.get(at..end).unwrap_or(&[]).to_vec();
                at += n;
                Arg::In(v)
            }
            _ => Arg::Out(take(&mut at, 4) as usize),
        });
    }
    *h.calls.entry(name).or_insert(0) += 1;
    if std::env::var_os("HF_GPU").is_some() {
        eprintln!("[gpu] {name}");
    }
    let (outs, ret) = rc(h, op, &args);
    let mut reply = Vec::new();
    let mut outs = outs.into_iter();
    for a in &args {
        if let Arg::Out(n) = a {
            let mut b = outs.next().unwrap_or_default();
            b.resize(*n, 0);
            reply.extend(b);
        }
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

fn rc(h: &mut Host, op: u32, a: &[Arg]) -> (Vec<Vec<u8>>, i64) {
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
                0x1F03 => HOST_FEATURES,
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
                1 => WIDTH,
                2 => HEIGHT,
                3 | 4 => DPI,
                5 => FPS,
                6 | 7 => 1,
                _ => 0,
            };
            (vec![], v as i64)
        }
        10008 => {
            let id = h.id();
            h.contexts.insert(id, a[0].u());
            (vec![], id as i64)
        }
        10009 => {
            h.contexts.remove(&a[0].u());
            none
        }
        10010 => {
            let id = h.id();
            h.surfaces.insert(id, 0);
            (vec![], id as i64)
        }
        10011 => {
            h.surfaces.remove(&a[0].u());
            none
        }
        10012 | 10035 => (vec![], h.create_buffer(a[0].u(), a[1].u(), a[2].u()) as i64),
        10048 => {
            let id = a[3].u();
            let len = (a[0].u() as usize * a[1].u() as usize * 4).min(64 << 20);
            h.buffers.insert(id, ColorBuffer { width: a[0].u(), height: a[1].u(), format: a[2].u(), pixels: vec![0; len], refs: 1 });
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
                    h.buffers.remove(&id);
                }
            }
            none
        }
        10015 => {
            h.surfaces.insert(a[0].u(), a[1].u());
            none
        }
        10016 => (vec![], 0),
        10017 => (vec![], 1),
        10018 => {
            h.posted = Some(a[0].u());
            h.frames += 1;
            none
        }
        10023 | 10064 => {
            // Read pixels back (RGBA rows of the requested rectangle).
            let (id, x, y, w, hh) = (a[0].u(), a[1].u() as usize, a[2].u() as usize, a[3].u() as usize, a[4].u() as usize);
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
        10024 | 10034 => {
            // Write pixels (RGBA: 4 bytes each; other formats are kept as given).
            let (id, x, y, w, hh) = (a[0].u(), a[1].u() as usize, a[2].u() as usize, a[3].u() as usize, a[4].u() as usize);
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
        10026 => (vec![], h.id() as i64),
        10027 => (vec![], 1),
        10029 => {
            let s = h.id() as u64;
            (vec![s.to_le_bytes().to_vec(), s.to_le_bytes().to_vec()], 0)
        }
        10030 => (vec![], 0x30F6), // EGL_CONDITION_SATISFIED_KHR
        10032 | 10047 => (vec![], 1),
        10038 => (vec![1u32.to_le_bytes().to_vec()], 0),
        10041 => (vec![h.posted.unwrap_or(0).to_le_bytes().to_vec()], 0),
        10042 => (vec![0u32.to_le_bytes().to_vec()], 0),
        10043 => (vec![0u32.to_le_bytes().to_vec(), 0u32.to_le_bytes().to_vec(), WIDTH.to_le_bytes().to_vec(), HEIGHT.to_le_bytes().to_vec()], 0),
        10049 | 10053 => (vec![], h.id() as i64),
        10065 => (vec![], 1),
        10066 => {
            let v = match a[1].u() {
                1 => WIDTH,
                2 => HEIGHT,
                3 | 4 => DPI,
                5 => FPS,
                _ => 0,
            };
            (vec![], v as i64)
        }
        // The host features the guest driver may use: OpenGL ES up to 3.0.
        10069 => string_answer(HOST_FEATURES, a[0].v()),
        _ => none,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let host: HostRef = Default::default();
        let p = Conn::new(host.clone());
        assert!(p.borrow_mut().write(b"pipe:nosuch\0").is_err());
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
        // rcChooseConfig(RGBA 8888 with depth): matches the first config.
        let mut args = 16u32.to_le_bytes().to_vec();
        args.extend(u32s(&[0x3021, 8, 0x3038, 0, 16, 4, 1]));
        let r = rc_call(&c, 10006, &args);
        assert_eq!(r, [0, 0, 0, 0, 1, 0, 0, 0]);
    }
}
