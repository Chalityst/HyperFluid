//! Running the guest's OpenGL ES on the host GPU (see [`crate::gpu`] for
//! the protocol and [`crate::hostgl`] for the host's GL).
//!
//! Each call is decoded by its entry in [`crate::gles_table`] and, in most
//! cases, made as is: the host's OpenGL ES function of the same name, with input
//! buffers passed as pointers and output buffers filled for the answer.
//! Object names need no translating: the guest asks the host to generate
//! them, and every host context shares one set of objects. What differs:
//!
//! - framebuffer 0 is the current window surface: a host framebuffer on
//!   its color buffer's texture, with a depth/stencil renderbuffer;
//! - a color buffer bound as a texture (`rcBindTexture`, the emulator's
//!   EGLImage) or renderbuffer (`rcBindRenderbuffer`) aliases that name to
//!   the color buffer's host texture;
//! - external textures (`GL_TEXTURE_EXTERNAL_OES`, `samplerExternalOES`)
//!   are 2D textures;
//! - vertex data and indices sent inline (`*Data`) are kept as client-side
//!   arrays; mapped buffers (`*AEMU`) are copied in and out.

use crate::gpu::{Arg, Host};
use crate::hostgl::Gl;
use std::collections::HashMap;

const TEXTURE_2D: u64 = 0x0DE1;
const TEXTURE_EXTERNAL: u64 = 0x8D65;
const FRAMEBUFFER: u64 = 0x8D40;
const READ_FRAMEBUFFER: u64 = 0x8CA8;
const DRAW_FRAMEBUFFER: u64 = 0x8CA9;
const RENDERBUFFER: u64 = 0x8D41;
const COLOR_ATTACHMENT0: u64 = 0x8CE0;
const DEPTH_STENCIL_ATTACHMENT: u64 = 0x821A;
const DEPTH24_STENCIL8: u64 = 0x88F0;
const RGBA: u64 = 0x1908;
const RGBA8: u64 = 0x8058;
const UNSIGNED_BYTE: u64 = 0x1401;

/// A guest context's host state.
#[derive(Default)]
pub struct Ctx {
    handle: usize,
    /// Window surface -> (framebuffer, color buffer, depth renderbuffer).
    fbos: HashMap<u32, (u32, u32, u32)>,
    sized: bool,
    /// The texture and renderbuffer names last bound (for rcBind*).
    bound_tex: u32,
    bound_rb: u32,
    /// Vertex data sent inline, by attribute (alive until replaced).
    arrays: HashMap<u32, Vec<u8>>,
}

/// A connection's current context and surfaces (`rcMakeCurrent`).
#[derive(Default, Clone, Copy)]
pub struct Cur {
    pub ctx: u32,
    pub draw: u32,
    pub read: u32,
}

/// Host GL state kept with [`Host`].
#[derive(Default)]
pub struct State {
    gl: Option<Gl>,
    tried: bool,
    ctxs: HashMap<u32, Ctx>,
    /// Guest texture / renderbuffer name -> the color buffer texture it shows.
    tex_alias: HashMap<u32, u32>,
    rb_alias: HashMap<u32, u32>,
    /// EGLImages made of a texture (`eglCreateImageKHR` with
    /// `EGL_GL_TEXTURE_2D_KHR`): image -> its host texture.
    images: HashMap<u32, u32>,
    /// Host textures whose own name is gone, while an image or another
    /// name still shows them.
    kept: Vec<u32>,
    post_fbo: u32,
    compose_prog: u32,
    #[cfg(windows)]
    show_prog: (u32, u32),
    compose_fbo: u32,
    /// Window surface -> the texture it is drawn in (texture, width, height).
    /// GL draws bottom row first, and color buffers hold the top row
    /// first, so a flush copies it into the color buffer upside down.
    backing: HashMap<u32, (u32, u32, u32)>,
    flip_fbos: (u32, u32),
    seen: HashMap<&'static str, ()>,
}

fn log() -> bool {
    std::env::var_os("HF_GPU").is_some()
}

#[cfg(windows)]
fn gl(g: &mut Gl, name: &str, a: &[u64]) -> u64 {
    let f = g.proc_(name);
    if f == 0 {
        return 0;
    }
    let mut s = [0u64; 16];
    s[..a.len()].copy_from_slice(a);
    // SAFETY: a GL function from the host driver, with integer arguments
    // and pointers valid for the call.
    unsafe { crate::hostgl::call(f, &s, 0) }
}

#[cfg(not(windows))]
fn gl(_: &mut Gl, _: &str, _: &[u64]) -> u64 {
    0
}

fn gen1(g: &mut Gl, name: &str) -> u32 {
    let mut n = 0u32;
    gl(g, name, &[1, &mut n as *mut u32 as u64]);
    n
}

impl State {
    /// Does an image or another name show this host texture?
    fn shown(&self, tex: u32) -> bool {
        [&self.tex_alias, &self.rb_alias, &self.images].iter().any(|m| m.values().any(|t| *t == tex))
    }

    /// The host GL, made on first use (`HF_GPU_HOST=0`: none).
    fn gl(&mut self) -> Option<&mut Gl> {
        if !self.tried {
            self.tried = true;
            if std::env::var("HF_GPU_HOST").map_or(true, |v| v != "0") {
                self.gl = Gl::new();
                if log() {
                    match self.gl.as_mut() {
                        Some(g) => {
                            let s = |g: &mut Gl, e: u64| {
                                let p = gl(g, "glGetString", &[e]) as *const std::ffi::c_char;
                                if p.is_null() { String::new() } else { unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy().into_owned() }
                            };
                            eprintln!("[gpu] host GL: {} / {} / {}", s(g, 0x1F00), s(g, 0x1F01), s(g, 0x1F02));
                        }
                        None => eprintln!("[gpu] host GL: unavailable"),
                    }
                }
            }
        }
        self.gl.as_mut()
    }

    pub fn active(&mut self) -> bool {
        self.gl().is_some()
    }

    /// Make the root context current, for work on shared objects.
    fn root(&mut self) -> Option<&mut Gl> {
        let g = self.gl()?;
        switch(g, 0);
        Some(g)
    }
}

/// The host OpenGL's vendor, renderer and version (None: no host GL).
pub fn host_info() -> Option<String> {
    let mut g = Gl::new()?;
    let mut s = |e: u64| {
        let p = gl(&mut g, "glGetString", &[e]) as *const std::ffi::c_char;
        if p.is_null() {
            String::new()
        } else {
            // SAFETY: glGetString answers a NUL-terminated string.
            unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy().into_owned()
        }
    };
    Some(format!("{} / {} / OpenGL {}", s(0x1F00), s(0x1F01), s(0x1F02)))
}

/// Switch host contexts (flushing the old one, so its commands are seen).
fn switch(g: &mut Gl, handle: usize) {
    #[cfg(windows)]
    {
        let want = if handle == 0 { g.root } else { handle as *mut std::ffi::c_void };
        if g.current() != want {
            gl(g, "glFlush", &[]);
            g.make_current(want);
        }
    }
    #[cfg(not(windows))]
    let _ = (g, handle);
}

/// A new color buffer's host texture (0 without host GL).
pub fn create_texture(h: &mut Host, width: u32, height: u32) -> u32 {
    let Some(g) = h.gles.root() else { return 0 };
    let t = gen1(g, "glGenTextures");
    gl(g, "glBindTexture", &[TEXTURE_2D, t as u64]);
    gl(g, "glTexImage2D", &[TEXTURE_2D, 0, RGBA8, width as u64, height as u64, 0, RGBA, UNSIGNED_BYTE, 0]);
    for (p, v) in [(0x2801, 0x2601), (0x2800, 0x2601), (0x2802, 0x812F), (0x2803, 0x812F)] {
        gl(g, "glTexParameteri", &[TEXTURE_2D, p, v]);
    }
    gl(g, "glBindTexture", &[TEXTURE_2D, 0]);
    t
}

pub fn delete_texture(h: &mut Host, tex: u32) {
    if tex == 0 {
        return;
    }
    h.gles.kept.push(tex);
    sweep(h);
}

/// How many textures wait for their last use to end.
pub fn kept(h: &Host) -> usize {
    h.gles.kept.len()
}

/// Delete the kept textures that nothing shows any more.
fn sweep(h: &mut Host) {
    let s = &mut h.gles;
    if s.kept.is_empty() {
        return;
    }
    let (kept, done): (Vec<u32>, Vec<u32>) = std::mem::take(&mut s.kept).into_iter().partition(|t| s.shown(*t));
    s.kept = kept;
    if let (Some(g), false) = (s.root(), done.is_empty()) {
        gl(g, "glDeleteTextures", &[done.len() as u64, done.as_ptr() as u64]);
    }
}

/// rcCreateClientImage: `image` stands for the guest's texture `name`.
pub fn create_image(h: &mut Host, image: u32, name: u32) {
    let t = h.gles.tex_alias.get(&name).copied().unwrap_or(name);
    h.gles.images.insert(image, t);
}

/// rcDestroyClientImage. (Textures it was bound to keep showing it.)
pub fn destroy_image(h: &mut Host, image: u32) {
    if h.gles.images.remove(&image).is_some() {
        sweep(h);
    }
}

/// rcUpdateColorBuffer: upload pixels.
#[allow(clippy::too_many_arguments)]
pub fn update(h: &mut Host, tex: u32, x: u32, y: u32, w: u32, hh: u32, format: u32, ty: u32, px: &[u8]) {
    if tex == 0 || px.is_empty() {
        return;
    }
    let Some(g) = h.gles.root() else { return };
    gl(g, "glBindTexture", &[TEXTURE_2D, tex as u64]);
    gl(g, "glPixelStorei", &[0x0CF5, 1]);
    gl(g, "glTexSubImage2D", &[TEXTURE_2D, 0, x as u64, y as u64, w as u64, hh as u64, format as u64, ty as u64, px.as_ptr() as u64]);
    gl(g, "glBindTexture", &[TEXTURE_2D, 0]);
}

/// The root context's framebuffer on `tex`, bound for reading.
fn read_fbo(s: &mut State, tex: u32) -> Option<&mut Gl> {
    let mut fbo = s.post_fbo;
    let g = s.root()?;
    if fbo == 0 {
        fbo = gen1(g, "glGenFramebuffers");
    }
    gl(g, "glBindFramebuffer", &[READ_FRAMEBUFFER, fbo as u64]);
    gl(g, "glFramebufferTexture2D", &[READ_FRAMEBUFFER, COLOR_ATTACHMENT0, TEXTURE_2D, tex as u64, 0]);
    s.post_fbo = fbo;
    s.gl.as_mut()
}

/// rcReadColorBuffer: read pixels back.
#[allow(clippy::too_many_arguments)]
pub fn read(h: &mut Host, tex: u32, x: u32, y: u32, w: u32, hh: u32, format: u32, ty: u32, len: usize) -> Option<Vec<u8>> {
    if tex == 0 {
        return None;
    }
    let g = read_fbo(&mut h.gles, tex)?;
    let mut out = vec![0u8; len];
    gl(g, "glPixelStorei", &[0x0D05, 1]);
    gl(g, "glReadPixels", &[x as u64, y as u64, w as u64, hh as u64, format as u64, ty as u64, out.as_mut_ptr() as u64]);
    gl(g, "glBindFramebuffer", &[READ_FRAMEBUFFER, 0]);
    Some(out)
}

/// Save a frame (RGBA rows, first at the top) as a BMP image.
fn save_bmp(path: &str, w: u32, hh: u32, rgba: &[u8]) {
    let size = 54 + rgba.len() as u32;
    let mut f = Vec::with_capacity(size as usize);
    f.extend(b"BM");
    for v in [size, 0, 54, 40] {
        f.extend(v.to_le_bytes());
    }
    f.extend((w as i32).to_le_bytes());
    // A negative height: rows top to bottom.
    f.extend((-(hh as i32)).to_le_bytes());
    f.extend(1u16.to_le_bytes());
    f.extend(32u16.to_le_bytes());
    for v in [0u32, rgba.len() as u32, 2835, 2835, 0, 0] {
        f.extend(v.to_le_bytes());
    }
    for px in rgba.as_chunks::<4>().0 {
        f.extend([px[2], px[1], px[0], 255]);
    }
    let _ = std::fs::write(path, f);
}

/// Save the frame that is on show as a BMP image.
pub fn save(h: &mut Host, path: &str) -> bool {
    let Some((tex, w, hh)) = h.posted.and_then(|id| h.buffers.get(&id)).map(|b| (b.tex, b.width, b.height)) else { return false };
    let px = read(h, tex, 0, 0, w, hh, RGBA as u32, UNSIGNED_BYTE as u32, (w * hh * 4) as usize);
    px.map(|px| save_bmp(path, w, hh, &px)).is_some()
}

/// Save the frame that is on show as a PNG image, as one sees it.
pub fn picture(h: &mut Host, path: &std::path::Path) -> bool {
    let Some((tex, w, hh)) = h.posted.and_then(|id| h.buffers.get(&id)).map(|b| (b.tex, b.width, b.height)) else { return false };
    let Some(px) = read(h, tex, 0, 0, w, hh, RGBA as u32, UNSIGNED_BYTE as u32, (w * hh * 4) as usize) else { return false };
    let (w, hh) = (w as usize, hh as usize);
    let (size, at): (_, Box<dyn Fn(usize, usize) -> usize>) = if crate::input::turned() == 0 {
        ((w, hh), Box::new(|x, y| y * w + x))
    } else {
        ((hh, w), Box::new(|x, y| x * w + w - 1 - y))
    };
    let mut rgb = Vec::with_capacity(w * hh * 3);
    for y in 0..size.1 {
        for x in 0..size.0 {
            let i = at(x, y) * 4;
            rgb.extend_from_slice(&px[i..i + 3]);
        }
    }
    std::fs::write(path, crate::png::write(size.0, size.1, &rgb)).is_ok()
}

/// Show the frame that is on show once more.
pub fn post_again(h: &mut Host) {
    if let Some((tex, w, hh)) = h.posted.and_then(|id| h.buffers.get(&id)).map(|b| (b.tex, b.width, b.height)) {
        post(h, tex, w, hh);
    }
}

/// After the window's size has changed: show the picture in the new one.
pub fn follow_window(h: &mut Host) {
    #[cfg(windows)]
    if h.gles.gl.as_ref().is_some_and(|g| g.resized()) {
        post_again(h);
    }
    #[cfg(not(windows))]
    let _ = h;
}

/// rcFBPost: show a color buffer in the window (its first row at the top),
/// and with `HF_SCREENSHOT=<file.bmp>` save it there.
pub fn post(h: &mut Host, tex: u32, width: u32, height: u32) {
    if tex == 0 {
        return;
    }
    if let Some(path) = std::env::var_os("HF_SCREENSHOT") {
        let len = (width * height * 4) as usize;
        if let Some(px) = read(h, tex, 0, 0, width, height, RGBA as u32, UNSIGNED_BYTE as u32, len) {
            save_bmp(&path.to_string_lossy(), width, height, &px);
        }
    }
    #[cfg(windows)]
    {
        let Some(prog) = show_program(&mut h.gles) else { return };
        let Some(g) = h.gles.root() else { return };
        let size = g.window_size();
        // (After a resize ANGLE's surface has the new size only from the
        // next swap on: draw once more.)
        let times = if g.drawn == size { 1 } else { 2 };
        for _ in 0..times {
            let Some(g) = h.gles.root() else { return };
            if !g.begin_present() {
                return;
            }
            draw_shown(g, prog, 0, tex, (width, height), size);
            g.drawn = size;
            g.present();
        }
    }
    #[cfg(not(windows))]
    let _ = (width, height);
}

/// Draw a picture as the window has it, on framebuffer `to` of this size.
#[cfg(windows)]
fn draw_shown(g: &mut Gl, prog: (u32, u32), to: u32, tex: u32, (width, height): (u32, u32), size: (i32, i32)) {
    let on_side = crate::input::turned() != 0;
    let shape = if on_side { (height, width) } else { (width, height) };
    let [x, y, w, hh] = crate::device::fit(shape.0, shape.1, size);
    let rim = [16, 8, 0].map(|k| (crate::frame::RIM_COLOR >> k & 255) as f32 / 255.0);
    gl(g, "glBindFramebuffer", &[FRAMEBUFFER, to as u64]);
    gl(g, "glViewport", &[0, 0, size.0 as u64, size.1 as u64]);
    for what in [0x0C11, 0x0BE2, 0x0B71, 0x0B44, 0x0B90] {
        gl(g, "glDisable", &[what]); // scissor, blending, depth, culling, stencil
    }
    if (w, hh) != size {
        call_f(g, "glClearColor", &[rim[0].to_bits() as u64, rim[1].to_bits() as u64, rim[2].to_bits() as u64, 1f32.to_bits() as u64], 0b1111);
        gl(g, "glClear", &[0x4000]);
    }
    gl(g, "glViewport", &[x as u64, (size.1 - y - hh) as u64, w as u64, hh as u64]);
    gl(g, "glUseProgram", &[prog.0 as u64]);
    let f = |g: &mut Gl, name: &std::ffi::CStr, v: &[f32]| {
        let at = gl(g, "glGetUniformLocation", &[prog.0 as u64, name.as_ptr() as u64]);
        let call = ["glUniform1fv", "glUniform2fv", "", "glUniform4fv"][v.len() - 1];
        gl(g, call, &[at, 1, v.as_ptr() as u64]);
    };
    f(g, c"turned", &[on_side as u8 as f32]);
    f(g, c"rim", &[rim[0], rim[1], rim[2], 1.0]);
    f(g, c"size", &[w as f32, hh as f32]);
    f(g, c"radius", &[14.0]);
    gl(g, "glActiveTexture", &[0x84C0]);
    gl(g, "glBindTexture", &[TEXTURE_2D, tex as u64]);
    gl(g, "glBindSampler", &[0, prog.1 as u64]);
    gl(g, "glDisableVertexAttribArray", &[0]);
    gl(g, "glDisableVertexAttribArray", &[1]);
    gl(g, "glDrawArrays", &[5, 0, 4]);
    gl(g, "glBindSampler", &[0, 0]);
    gl(g, "glBindTexture", &[TEXTURE_2D, 0]);
}

pub fn create_context(h: &mut Host, id: u32) {
    let Some(g) = h.gles.gl() else { return };
    #[cfg(windows)]
    let handle = g.create_context() as usize;
    #[cfg(not(windows))]
    let handle = {
        let _ = g;
        0
    };
    h.gles.ctxs.insert(id, Ctx { handle, ..Default::default() });
}

pub fn destroy_context(h: &mut Host, id: u32) {
    if let Some(c) = h.gles.ctxs.remove(&id) {
        if let Some(g) = h.gles.gl() {
            // (Framebuffers go with it, but renderbuffers are everybody's.)
            switch(g, c.handle);
            for (_, _, rb) in c.fbos.values() {
                gl(g, "glDeleteRenderbuffers", &[1, rb as *const u32 as u64]);
            }
            #[cfg(windows)]
            g.delete_context(c.handle as *mut std::ffi::c_void);
            #[cfg(not(windows))]
            let _ = (g, c);
        }
    }
}

/// The framebuffer for window surface `surface` in context `cid` (made if
/// needed, and re-attached when the surface's color buffer changed).
fn surface_fbo(h: &mut Host, cid: u32, surface: u32) -> u32 {
    let Some(&cb) = h.surfaces.get(&surface) else { return 0 };
    let Some((w, hh)) = h.buffers.get(&cb).map(|b| (b.width, b.height)) else { return 0 };
    let tex = match h.gles.backing.get(&surface) {
        Some(&(t, bw, bh)) if (bw, bh) == (w, hh) => t,
        old => {
            if let Some(&(t, _, _)) = old {
                delete_texture(h, t);
            }
            let t = create_texture(h, w, hh);
            h.gles.backing.insert(surface, (t, w, hh));
            t
        }
    };
    let s = &mut h.gles;
    let Some(c) = s.ctxs.get(&cid) else { return 0 };
    let (handle, old, bound_rb) = (c.handle, c.fbos.get(&surface).copied(), c.bound_rb);
    let Some(g) = s.gl.as_mut() else { return 0 };
    switch(g, handle);
    if let Some((fbo, have, _)) = old {
        if have == tex {
            return fbo;
        }
    }
    let fbo = old.map_or_else(|| gen1(g, "glGenFramebuffers"), |o| o.0);
    let rb = match old {
        Some((_, _, rb)) => rb,
        None => gen1(g, "glGenRenderbuffers"),
    };
    gl(g, "glBindFramebuffer", &[FRAMEBUFFER, fbo as u64]);
    gl(g, "glFramebufferTexture2D", &[FRAMEBUFFER, COLOR_ATTACHMENT0, TEXTURE_2D, tex as u64, 0]);
    gl(g, "glBindRenderbuffer", &[RENDERBUFFER, rb as u64]);
    gl(g, "glRenderbufferStorage", &[RENDERBUFFER, DEPTH24_STENCIL8, w as u64, hh as u64]);
    gl(g, "glFramebufferRenderbuffer", &[FRAMEBUFFER, DEPTH_STENCIL_ATTACHMENT, RENDERBUFFER, rb as u64]);
    gl(g, "glBindRenderbuffer", &[RENDERBUFFER, bound_rb as u64]);
    if let Some(c) = s.ctxs.get_mut(&cid) {
        c.fbos.insert(surface, (fbo, tex, rb));
    }
    fbo
}

/// rcFlushWindowColorBuffer: copy what was drawn in the window surface
/// into its color buffer, top row first.
pub fn flush_surface(h: &mut Host, surface: u32) {
    let Some(&(src, w, hh)) = h.gles.backing.get(&surface) else { return };
    let Some(dst) = h.surfaces.get(&surface).and_then(|cb| h.buffers.get(cb)).map(|b| b.tex) else { return };
    if dst == 0 {
        return;
    }
    let (mut rf, mut df) = h.gles.flip_fbos;
    let Some(g) = h.gles.root() else { return };
    if rf == 0 {
        rf = gen1(g, "glGenFramebuffers");
        df = gen1(g, "glGenFramebuffers");
    }
    gl(g, "glBindFramebuffer", &[READ_FRAMEBUFFER, rf as u64]);
    gl(g, "glFramebufferTexture2D", &[READ_FRAMEBUFFER, COLOR_ATTACHMENT0, TEXTURE_2D, src as u64, 0]);
    gl(g, "glBindFramebuffer", &[DRAW_FRAMEBUFFER, df as u64]);
    gl(g, "glFramebufferTexture2D", &[DRAW_FRAMEBUFFER, COLOR_ATTACHMENT0, TEXTURE_2D, dst as u64, 0]);
    gl(g, "glBlitFramebuffer", &[0, 0, w as u64, hh as u64, 0, hh as u64, w as u64, 0, 0x4000, 0x2600]);
    gl(g, "glBindFramebuffer", &[FRAMEBUFFER, 0]);
    h.gles.flip_fbos = (rf, df);
}

/// rcDestroyWindowSurface: free its drawing texture, and first what each
/// context has made to draw in it (that would keep the texture's memory).
pub fn destroy_surface(h: &mut Host, surface: u32) {
    let made: Vec<_> = h.gles.ctxs.values_mut().filter_map(|c| c.fbos.remove(&surface).map(|f| (c.handle, f))).collect();
    if let (Some(g), false) = (h.gles.gl(), made.is_empty()) {
        for (handle, (fbo, _, rb)) in &made {
            switch(g, *handle);
            gl(g, "glDeleteFramebuffers", &[1, fbo as *const u32 as u64]);
            gl(g, "glDeleteRenderbuffers", &[1, rb as *const u32 as u64]);
        }
    }
    if let Some((t, _, _)) = h.gles.backing.remove(&surface) {
        delete_texture(h, t);
    }
}

/// rcMakeCurrent: switch to the context and bind its draw surface.
pub fn make_current(h: &mut Host, cur: Cur) {
    if !h.gles.active() {
        return;
    }
    let Some(handle) = h.gles.ctxs.get(&cur.ctx).map(|c| c.handle) else {
        if let Some(g) = h.gles.gl() {
            switch(g, 0);
        }
        return;
    };
    if let Some(g) = h.gles.gl() {
        switch(g, handle);
    }
    if cur.draw == 0 {
        return;
    }
    let fbo = surface_fbo(h, cur.ctx, cur.draw);
    let size = h.surfaces.get(&cur.draw).and_then(|cb| h.buffers.get(cb)).map(|b| (b.width, b.height));
    let s = &mut h.gles;
    let first = s.ctxs.get_mut(&cur.ctx).map(|c| !std::mem::replace(&mut c.sized, true)).unwrap_or(false);
    let Some(g) = s.gl.as_mut() else { return };
    gl(g, "glBindFramebuffer", &[FRAMEBUFFER, fbo as u64]);
    if let (true, Some((w, hh))) = (first, size) {
        // As EGL does on a context's first eglMakeCurrent.
        gl(g, "glViewport", &[0, 0, w as u64, hh as u64]);
        gl(g, "glScissor", &[0, 0, w as u64, hh as u64]);
    }
}

/// rcBindTexture / rcBindRenderbuffer: the bound name shows the color buffer.
pub fn bind_color_buffer(h: &mut Host, cur: Cur, tex: u32, renderbuffer: bool) {
    if tex == 0 {
        return;
    }
    let Some(c) = h.gles.ctxs.get(&cur.ctx) else { return };
    let (handle, t, rb) = (c.handle, c.bound_tex, c.bound_rb);
    if renderbuffer {
        h.gles.rb_alias.insert(rb, tex);
        return;
    }
    h.gles.tex_alias.insert(t, tex);
    if let Some(g) = h.gles.gl() {
        switch(g, handle);
        gl(g, "glBindTexture", &[TEXTURE_2D, tex as u64]);
    }
    sweep(h);
}

/// GLSL ES for the host compiler.
fn shader_source(src: &str) -> String {
    let mut out = String::new();
    for line in src.lines() {
        let t = line.trim_start();
        if t.starts_with("#extension") && t.contains("GL_OES_EGL_image_external") {
            out.push_str("// (external images are 2D textures here)\n");
            continue;
        }
        out.push_str(&line.replace("samplerExternalOES", "sampler2D"));
        out.push('\n');
    }
    out
}

/// One GLES call: (output buffers, return value).
pub(crate) fn call(h: &mut Host, cur: Cur, name: &'static str, spec: &str, a: &mut [Arg]) -> (Vec<Vec<u8>>, u64) {
    let fresh = h.gles.seen.insert(name, ()).is_none();
    if fresh && log() {
        eprintln!("[gpu] {name}");
    }
    let Some(handle) = h.gles.ctxs.get(&cur.ctx).map(|c| c.handle) else {
        // No host context: answer with zeros.
        return (Vec::new(), 0);
    };
    if !h.gles.active() {
        return (Vec::new(), 0);
    }
    {
        let g = h.gles.gl.as_mut().unwrap();
        switch(g, handle);
    }
    let v = |a: &[Arg], k: usize| a.get(k).map_or(0, Arg::v);
    let ext = |x: u64| if x == TEXTURE_EXTERNAL { TEXTURE_2D } else { x };
    // Calls that are translated.
    match name {
        "glShaderString" => {
            let src = match &a[1] {
                Arg::In(b) => String::from_utf8_lossy(b).trim_end_matches('\0').to_string(),
                _ => String::new(),
            };
            let src = shader_source(&src);
            let p = src.as_ptr();
            let len = src.len() as i32;
            let g = h.gles.gl.as_mut().unwrap();
            gl(g, "glShaderSource", &[v(a, 0), 1, &p as *const _ as u64, &len as *const i32 as u64]);
            return (Vec::new(), 0);
        }
        "glCompileShader" => {
            let g = h.gles.gl.as_mut().unwrap();
            gl(g, "glCompileShader", &[v(a, 0)]);
            if log() {
                let mut ok = 0i32;
                gl(g, "glGetShaderiv", &[v(a, 0), 0x8B81, &mut ok as *mut i32 as u64]);
                if ok == 0 {
                    let mut buf = vec![0u8; 4096];
                    let mut n = 0i32;
                    gl(g, "glGetShaderInfoLog", &[v(a, 0), 4096, &mut n as *mut i32 as u64, buf.as_mut_ptr() as u64]);
                    eprintln!("[gpu] shader {} failed: {}", v(a, 0), String::from_utf8_lossy(&buf[..n.max(0) as usize]));
                }
            }
            return (Vec::new(), 0);
        }
        "glVertexAttribPointerData" | "glVertexAttribIPointerDataAEMU" => {
            // (indx, size, type, [normalized,] stride, data, datalen): the
            // data is packed tightly.
            let data = a.iter().find_map(|x| if let Arg::In(b) = x { Some(b.clone()) } else { None }).unwrap_or_default();
            let indx = v(a, 0) as u32;
            let c = h.gles.ctxs.get_mut(&cur.ctx).unwrap();
            c.arrays.insert(indx, data);
            let p = c.arrays[&indx].as_ptr() as u64;
            let g = h.gles.gl.as_mut().unwrap();
            if name == "glVertexAttribPointerData" {
                gl(g, "glVertexAttribPointer", &[v(a, 0), v(a, 1), v(a, 2), v(a, 3), 0, p]);
            } else {
                gl(g, "glVertexAttribIPointer", &[v(a, 0), v(a, 1), v(a, 2), 0, p]);
            }
            return (Vec::new(), 0);
        }
        "glBindFramebuffer" => {
            let fb = if v(a, 1) == 0 { surface_fbo(h, cur.ctx, cur.draw) as u64 } else { v(a, 1) };
            let g = h.gles.gl.as_mut().unwrap();
            gl(g, "glBindFramebuffer", &[v(a, 0), fb]);
            return (Vec::new(), 0);
        }
        "glBindTexture" => {
            let name_ = v(a, 1) as u32;
            let t = h.gles.tex_alias.get(&name_).copied().unwrap_or(name_);
            if let Some(c) = h.gles.ctxs.get_mut(&cur.ctx) {
                c.bound_tex = name_;
            }
            let g = h.gles.gl.as_mut().unwrap();
            gl(g, "glBindTexture", &[ext(v(a, 0)), t as u64]);
            return (Vec::new(), 0);
        }
        "glBindRenderbuffer" => {
            if let Some(c) = h.gles.ctxs.get_mut(&cur.ctx) {
                c.bound_rb = v(a, 1) as u32;
            }
        }
        "glFramebufferTexture2D" => {
            let name_ = v(a, 3) as u32;
            let t = h.gles.tex_alias.get(&name_).copied().unwrap_or(name_);
            let g = h.gles.gl.as_mut().unwrap();
            gl(g, "glFramebufferTexture2D", &[v(a, 0), v(a, 1), ext(v(a, 2)), t as u64, v(a, 4)]);
            return (Vec::new(), 0);
        }
        "glFramebufferRenderbuffer" => {
            if let Some(&t) = h.gles.rb_alias.get(&(v(a, 3) as u32)) {
                let g = h.gles.gl.as_mut().unwrap();
                gl(g, "glFramebufferTexture2D", &[v(a, 0), v(a, 1), TEXTURE_2D, t as u64, 0]);
                return (Vec::new(), 0);
            }
        }
        "glDeleteTextures" => {
            if let Arg::In(b) = &mut a[1] {
                for c in b.as_chunks_mut::<4>().0 {
                    let n = u32::from_le_bytes(*c);
                    // The alias goes; the texture it showed stays. So does
                    // one that others show (name 0 is skipped).
                    h.gles.tex_alias.remove(&n);
                    if n != 0 && h.gles.shown(n) {
                        h.gles.kept.push(n);
                        *c = [0; 4];
                    }
                }
            }
            sweep(h);
            // (The sweep may have changed the context.)
            switch(h.gles.gl.as_mut().unwrap(), handle);
        }
        // (Color buffers come by rcBindTexture and rcBindRenderbuffer.)
        "glEGLImageTargetTexture2DOES" | "glEGLImageTargetRenderbufferStorageOES" => {
            if let Some(&t) = h.gles.images.get(&(v(a, 1) as u32)) {
                bind_color_buffer(h, cur, t, name.contains("Renderbuffer"));
            }
            return (Vec::new(), 0);
        }
        // Saved programs don't work: the guest's encoder learns a program's
        // uniforms and attributes only when it links one itself, and with
        // a loaded one draws nothing. There are no binary formats, so apps
        // compile their shaders (and Android's renderer ignores the
        // programs it saved before).
        "glGetIntegerv" if v(a, 0) == 0x87FE => return (vec![vec![0; 4]], 0), // GL_NUM_PROGRAM_BINARY_FORMATS
        "glGetIntegerv" if v(a, 0) == 0x87FF => return (vec![vec![0; 4]], 0), // GL_PROGRAM_BINARY_FORMATS
        "glGetProgramiv" if v(a, 1) == 0x8741 => return (vec![vec![0; 4]], 0), // GL_PROGRAM_BINARY_LENGTH
        "glProgramBinary" => return (Vec::new(), 0), // (the program stays unlinked)
        "glFinishRoundTrip" => {
            let g = h.gles.gl.as_mut().unwrap();
            gl(g, "glFinish", &[]);
            return (Vec::new(), 0);
        }
        "glGetCompressedTextureFormats" => {
            let n = v(a, 0) as usize;
            let mut out = vec![0u8; n * 4];
            let g = h.gles.gl.as_mut().unwrap();
            if n > 0 {
                gl(g, "glGetIntegerv", &[0x86A3, out.as_mut_ptr() as u64]);
            }
            return (vec![out], 0);
        }
        "glBufferDataSyncAEMU" => {
            let p = match &a[2] {
                Arg::In(b) if !b.is_empty() => b.as_ptr() as u64,
                _ => 0,
            };
            let g = h.gles.gl.as_mut().unwrap();
            gl(g, "glBufferData", &[v(a, 0), v(a, 1), p, v(a, 3)]);
            return (Vec::new(), 1);
        }
        "glMapBufferRangeAEMU" => {
            // (target, offset, length, access, mapped): the current contents.
            let len = v(a, 2) as usize;
            let mut out = vec![0u8; len];
            if v(a, 3) & 1 != 0 && len > 0 {
                let g = h.gles.gl.as_mut().unwrap();
                let p = gl(g, "glMapBufferRange", &[v(a, 0), v(a, 1), len as u64, 1]) as *const u8;
                if !p.is_null() {
                    // SAFETY: the host mapped `len` readable bytes.
                    out.copy_from_slice(unsafe { std::slice::from_raw_parts(p, len) });
                    gl(g, "glUnmapBuffer", &[v(a, 0)]);
                }
            }
            return (vec![out], 0);
        }
        "glUnmapBufferAEMU" | "glFlushMappedBufferRangeAEMU" => {
            // (target, offset, length, access, guest_buffer[, out_res]).
            if let Arg::In(b) = &a[4] {
                if v(a, 3) & 2 != 0 && !b.is_empty() {
                    let g = h.gles.gl.as_mut().unwrap();
                    gl(g, "glBufferSubData", &[v(a, 0), v(a, 1), b.len() as u64, b.as_ptr() as u64]);
                }
            }
            return (vec![vec![1]], 0);
        }
        _ => {}
    }
    // The host function: the same name, or the plain call behind the
    // protocol's inline-data and offset variants.
    let base = match name {
        "glDrawElementsData" | "glDrawElementsOffset" => "glDrawElements",
        "glVertexAttribPointerOffset" => "glVertexAttribPointer",
        _ => name.strip_suffix("DataAEMU").or_else(|| name.strip_suffix("OffsetAEMU")).unwrap_or(name),
    };
    let mut slots = [0u64; 16];
    let mut outs: Vec<Vec<u8>> = Vec::new();
    let mut floats = 0u8;
    for (k, (x, c)) in a.iter_mut().zip(spec.chars()).enumerate().take(16) {
        slots[k] = match x {
            Arg::Val(v) => *v,
            Arg::In(b) | Arg::Both(b) => {
                if b.is_empty() {
                    0
                } else {
                    b.as_ptr() as u64
                }
            }
            Arg::Out(n) => {
                // (A guest NULL arrives as length 0: the host gets NULL.)
                outs.push(vec![0; *n]);
                if *n == 0 {
                    0
                } else {
                    outs.last_mut().unwrap().as_mut_ptr() as u64
                }
            }
        };
        if c == 'f' && k < 4 {
            floats |= 1 << k;
        }
    }
    // Targets and formats desktop GL names differently.
    if base.starts_with("glTexParameter") || base.starts_with("glGetTexParameter") || base == "glGenerateMipmap" {
        slots[0] = ext(slots[0]);
    }
    let g = h.gles.gl.as_mut().unwrap();
    let f = g.proc_(base);
    if f == 0 {
        if fresh {
            eprintln!("[gpu] host GL has no {base}");
        }
        return (outs, 0);
    }
    #[cfg(windows)]
    // SAFETY: a host GL function, called with the guest's arguments; each
    // pointer is to a buffer alive until the call returns (client arrays:
    // kept in the context).
    let ret = unsafe { crate::hostgl::call(f, &slots, floats) };
    #[cfg(not(windows))]
    let ret = {
        let _ = (f, floats);
        0
    };
    // Both-way buffers answer with their new contents.
    let mut both = a.iter().filter_map(|x| if let Arg::Both(b) = x { Some(b.clone()) } else { None });
    let mut answer = Vec::new();
    let mut oi = outs.into_iter();
    for (x, _) in a.iter().zip(spec.chars()) {
        match x {
            Arg::Out(_) => answer.push(oi.next().unwrap_or_default()),
            Arg::Both(_) => answer.push(both.next().unwrap_or_default()),
            _ => {}
        }
    }
    (answer, ret)
}

/// One layer for [`compose`] (renderControl's `ComposeLayer`).
pub struct Layer {
    /// The layer's color buffer texture and size (0: none).
    pub tex: u32,
    pub size: (u32, u32),
    /// HWC2 composition: 3 is a solid color.
    pub mode: i32,
    /// Where it goes on the display: left, top, right, bottom.
    pub frame: [i32; 4],
    /// The part of the buffer shown: left, top, right, bottom.
    pub crop: [f32; 4],
    /// HWC2 blending: 1 none, 2 premultiplied, 3 coverage.
    pub blend: i32,
    pub alpha: f32,
    pub color: [u8; 4],
    /// HWC transform: 1 flip H, 2 flip V, 4 rotate 90.
    pub transform: i32,
}

const COMPOSE_VS: &str = "#version 300 es
in vec2 pos;
in vec2 uv;
out vec2 v_uv;
void main() { v_uv = uv; gl_Position = vec4(pos, 0.0, 1.0); }
";
const COMPOSE_FS: &str = "#version 300 es
precision mediump float;
in vec2 v_uv;
uniform sampler2D tex;
uniform vec4 tint;
uniform float solid;
out vec4 color;
void main() { color = mix(texture(tex, v_uv) * tint.a, tint, solid); }
";

/// The root context's composition program (made on first use).
/// The window's picture: a texture (its first row at the top), perhaps
/// turned on its side, with round corners in the color of the rim.
#[cfg(windows)]
const SHOW_VS: &str = "#version 300 es
uniform float turned;
out highp vec2 at;
out highp vec2 uv;
void main() {
    at = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    uv = turned > 0.5 ? vec2(1.0 - at.y, at.x) : at;
    gl_Position = vec4(at.x * 2.0 - 1.0, 1.0 - at.y * 2.0, 0.0, 1.0);
}
";
#[cfg(windows)]
const SHOW_FS: &str = "#version 300 es
precision highp float;
uniform sampler2D tex;
uniform vec4 rim;
uniform vec2 size;
uniform float radius;
in highp vec2 at;
in highp vec2 uv;
out vec4 color;
void main() {
    vec2 d = abs(at - 0.5) * size - size * 0.5 + radius;
    float far = length(max(d, 0.0)) - radius;
    color = mix(vec4(texture(tex, uv).rgb, 1.0), rim, clamp(far + 0.5, 0.0, 1.0));
}
";

/// The program, and the sampler, that show the picture.
#[cfg(windows)]
fn show_program(s: &mut State) -> Option<(u32, u32)> {
    if s.show_prog.0 == 0 {
        let g = s.root()?;
        let prog = program(g, SHOW_VS, SHOW_FS);
        let sampler = gen1(g, "glGenSamplers");
        for (what, v) in [(0x2801, 0x2601), (0x2800, 0x2601), (0x2802, 0x812f), (0x2803, 0x812f)] {
            gl(g, "glSamplerParameteri", &[sampler as u64, what, v]); // linear, to the edge
        }
        s.show_prog = (prog, sampler);
    }
    Some(s.show_prog)
}

fn program(g: &mut Gl, vs: &str, fs: &str) -> u32 {
    let shader = |g: &mut Gl, kind: u64, src: &str| {
        let sh = gl(g, "glCreateShader", &[kind]) as u32;
        let p = src.as_ptr();
        let len = src.len() as i32;
        gl(g, "glShaderSource", &[sh as u64, 1, &p as *const _ as u64, &len as *const i32 as u64]);
        gl(g, "glCompileShader", &[sh as u64]);
        sh
    };
    let (vs, fs) = (shader(g, 0x8B31, vs), shader(g, 0x8B30, fs));
    let prog = gl(g, "glCreateProgram", &[]) as u32;
    gl(g, "glAttachShader", &[prog as u64, vs as u64]);
    gl(g, "glAttachShader", &[prog as u64, fs as u64]);
    gl(g, "glBindAttribLocation", &[prog as u64, 0, c"pos".as_ptr() as u64]);
    gl(g, "glBindAttribLocation", &[prog as u64, 1, c"uv".as_ptr() as u64]);
    gl(g, "glLinkProgram", &[prog as u64]);
    let mut ok = 0i32;
    gl(g, "glGetProgramiv", &[prog as u64, 0x8B82, &mut ok as *mut i32 as u64]);
    if ok == 0 {
        let mut text = [0u8; 1024];
        gl(g, "glGetProgramInfoLog", &[prog as u64, 1024, 0, text.as_mut_ptr() as u64]);
        eprintln!("[gpu] a program of ours: {}", String::from_utf8_lossy(&text).trim_end_matches('\0'));
        for sh in [vs, fs] {
            text = [0; 1024];
            gl(g, "glGetShaderInfoLog", &[sh as u64, 1024, 0, text.as_mut_ptr() as u64]);
            eprintln!("[gpu] {}", String::from_utf8_lossy(&text).trim_end_matches('\0'));
        }
    }
    prog
}

fn compose_program(s: &mut State) -> Option<u32> {
    if s.compose_prog != 0 {
        return Some(s.compose_prog);
    }
    let g = s.root()?;
    let prog = program(g, COMPOSE_VS, COMPOSE_FS);
    let fbo = gen1(g, "glGenFramebuffers");
    s.compose_prog = prog;
    s.compose_fbo = fbo;
    Some(prog)
}

/// rcCompose: draw the layers, in order, into the target color buffer
/// (first row at the top, as everywhere).
pub fn compose(h: &mut Host, target: u32, size: (u32, u32), layers: &[Layer]) {
    if target == 0 {
        return;
    }
    let Some(prog) = compose_program(&mut h.gles) else { return };
    let fbo = h.gles.compose_fbo;
    let Some(g) = h.gles.root() else { return };
    let (tw, th) = (size.0.max(1) as f32, size.1.max(1) as f32);
    gl(g, "glBindFramebuffer", &[FRAMEBUFFER, fbo as u64]);
    gl(g, "glFramebufferTexture2D", &[FRAMEBUFFER, COLOR_ATTACHMENT0, TEXTURE_2D, target as u64, 0]);
    gl(g, "glViewport", &[0, 0, size.0 as u64, size.1 as u64]);
    gl(g, "glDisable", &[0x0C11]); // scissor
    gl(g, "glClearColor", &[0, 0, 0, 0]);
    gl(g, "glClear", &[0x4000]);
    gl(g, "glUseProgram", &[prog as u64]);
    let loc = |g: &mut Gl, name: &std::ffi::CStr| gl(g, "glGetUniformLocation", &[prog as u64, name.as_ptr() as u64]);
    let (tint_at, solid_at, tex_at) = (loc(g, c"tint"), loc(g, c"solid"), loc(g, c"tex"));
    gl(g, "glUniform1i", &[tex_at, 0]);
    gl(g, "glActiveTexture", &[0x84C0]);
    gl(g, "glEnableVertexAttribArray", &[0]);
    gl(g, "glEnableVertexAttribArray", &[1]);
    for l in layers {
        let solid = l.mode == 3;
        if !solid && l.tex == 0 {
            continue;
        }
        // Corners TL, TR, BR, BL: positions on the target, and the
        // texture coordinates shown there (after the transform).
        let x = |px: i32| 2.0 * px as f32 / tw - 1.0;
        let y = |py: i32| 2.0 * py as f32 / th - 1.0;
        let [fl, ft, fr, fb] = l.frame;
        let pos = [x(fl), y(ft), x(fr), y(ft), x(fr), y(fb), x(fl), y(fb)];
        let (bw, bh) = (l.size.0.max(1) as f32, l.size.1.max(1) as f32);
        let (mut u0, mut v0, mut u1, mut v1) = (l.crop[0] / bw, l.crop[1] / bh, l.crop[2] / bw, l.crop[3] / bh);
        if l.transform & 1 != 0 {
            std::mem::swap(&mut u0, &mut u1);
        }
        if l.transform & 2 != 0 {
            std::mem::swap(&mut v0, &mut v1);
        }
        let mut uv = [(u0, v0), (u1, v0), (u1, v1), (u0, v1)];
        if l.transform & 4 != 0 {
            // Rotated 90 degrees clockwise: the top left shows the source's bottom left.
            uv.rotate_right(1);
        }
        let uvs: Vec<f32> = uv.iter().flat_map(|&(u, v)| [u, v]).collect();
        // Two triangles: TL TR BR, TL BR BL.
        let order = [0usize, 1, 2, 0, 2, 3];
        let p: Vec<f32> = order.iter().flat_map(|&k| [pos[2 * k], pos[2 * k + 1]]).collect();
        let t: Vec<f32> = order.iter().flat_map(|&k| [uvs[2 * k], uvs[2 * k + 1]]).collect();
        let c = l.color.map(|v| v as f32 / 255.0);
        let tint = if solid { [c[0] * c[3], c[1] * c[3], c[2] * c[3], c[3] * l.alpha] } else { [l.alpha; 4] };
        call_f(g, "glUniform4f", &[tint_at, tint[0].to_bits() as u64, tint[1].to_bits() as u64, tint[2].to_bits() as u64, tint[3].to_bits() as u64], 0b11110);
        call_f(g, "glUniform1f", &[solid_at, (if solid { 1.0f32 } else { 0.0 }).to_bits() as u64], 0b10);
        gl(g, "glBindTexture", &[TEXTURE_2D, l.tex as u64]);
        match l.blend {
            2 => {
                gl(g, "glEnable", &[0x0BE2]);
                gl(g, "glBlendFunc", &[1, 0x0303]);
            }
            3 => {
                gl(g, "glEnable", &[0x0BE2]);
                gl(g, "glBlendFuncSeparate", &[0x0302, 0x0303, 1, 0x0303]);
            }
            _ => {
                gl(g, "glDisable", &[0x0BE2]);
            }
        }
        gl(g, "glVertexAttribPointer", &[0, 2, 0x1406, 0, 0, p.as_ptr() as u64]);
        gl(g, "glVertexAttribPointer", &[1, 2, 0x1406, 0, 0, t.as_ptr() as u64]);
        gl(g, "glDrawArrays", &[4, 0, 6]);
    }
    gl(g, "glDisable", &[0x0BE2]);
    gl(g, "glBindTexture", &[TEXTURE_2D, 0]);
    gl(g, "glBindFramebuffer", &[FRAMEBUFFER, 0]);
}

/// A GL call with float arguments (bit k of `floats`: argument k is a float).
#[cfg(windows)]
fn call_f(g: &mut Gl, name: &str, a: &[u64], floats: u8) -> u64 {
    let f = g.proc_(name);
    if f == 0 {
        return 0;
    }
    let mut s = [0u64; 16];
    s[..a.len()].copy_from_slice(a);
    // SAFETY: a GL function from the host driver, with these argument kinds.
    unsafe { crate::hostgl::call(f, &s, floats) }
}

#[cfg(not(windows))]
fn call_f(_: &mut Gl, _: &str, _: &[u64], _: u8) -> u64 {
    0
}

/// ANGLE is used by one thread at a time, as in a real run: tests that
/// open it take turns.
#[cfg(test)]
pub(crate) static TEST_GL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_texture_lives_while_something_shows_it() {
        let mut h = Host::default();
        // Image 5 of texture 9, which name 20 shows too.
        create_image(&mut h, 5, 9);
        h.gles.tex_alias.insert(20, 9);
        // An image of a name that shows another is one of that one.
        create_image(&mut h, 6, 20);
        assert_eq!(h.gles.images[&6], 9);
        delete_texture(&mut h, 9);
        destroy_image(&mut h, 5);
        destroy_image(&mut h, 6);
        assert_eq!(h.gles.kept, [9], "name 20 still shows it");
        h.gles.tex_alias.remove(&20);
        sweep(&mut h);
        assert!(h.gles.kept.is_empty());
        delete_texture(&mut h, 3);
        assert!(h.gles.kept.is_empty(), "nothing shows it");
    }

    /// Needs ANGLE (`HF_ANGLE_DIR`); without it there is nothing to test.
    #[cfg(windows)]
    #[test]
    fn a_linked_program_goes_into_the_shader_cache() {
        let _one = crate::gles::TEST_GL.lock().unwrap_or_else(|e| e.into_inner());
        if std::env::var_os("HF_ANGLE_DIR").is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("hf-angle-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::shaders::start(&dir);
        crate::shaders::start(&dir); // (as a second init does)
        let mut g = Gl::new().expect("ANGLE");
        let g = &mut g;
        let build = |g: &mut Gl| {
            let prog = gl(g, "glCreateProgram", &[]);
            for (kind, src) in [
                (0x8B31u64, &b"#version 300 es\nin vec4 p; void main() { gl_Position = p; }\0"[..]),
                (0x8B30, &b"#version 300 es\nprecision highp float; out vec4 c; void main() { c = vec4(1.0, 0.0, 0.5, 1.0); }\0"[..]),
            ] {
                let sh = gl(g, "glCreateShader", &[kind]);
                let text = src.as_ptr();
                gl(g, "glShaderSource", &[sh, 1, &text as *const _ as u64, 0]);
                gl(g, "glCompileShader", &[sh]);
                gl(g, "glAttachShader", &[prog, sh]);
            }
            gl(g, "glLinkProgram", &[prog]);
            let mut ok = 0i32;
            gl(g, "glGetProgramiv", &[prog, 0x8B82, &mut ok as *mut i32 as u64]);
            assert_eq!(ok, 1);
            gl(g, "glUseProgram", &[prog]);
            gl(g, "glDrawArrays", &[4, 0, 3]);
            gl(g, "glFinish", &[]);
        };
        let t = std::time::Instant::now();
        build(g);
        let first = t.elapsed();
        let size = std::fs::metadata(dir.join(crate::shaders::NAME)).unwrap().len();
        let t = std::time::Instant::now();
        build(g);
        eprintln!("first {first:?}, again {:?}, {size} bytes kept", t.elapsed());
        crate::shaders::with(|c| *c = Default::default());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(size > 0, "nothing was kept");
    }

    #[cfg(windows)]
    #[test]
    fn the_window_shows_the_picture() {
        let _one = crate::gles::TEST_GL.lock().unwrap_or_else(|e| e.into_inner());
        if std::env::var_os("HF_ANGLE_DIR").is_none() {
            return;
        }
        let mut h = Host::default();
        let (from, to) = (create_texture(&mut h, 80, 160), create_texture(&mut h, 80, 160));
        // The upper half red, the lower one blue.
        let px: Vec<u8> = (0..160).flat_map(|y| [if y < 80 { [255u8, 0, 0, 0] } else { [0, 0, 255, 0] }; 80]).flatten().collect();
        let prog = show_program(&mut h.gles).unwrap();
        let g = h.gles.root().unwrap();
        gl(g, "glBindTexture", &[TEXTURE_2D, from as u64]);
        gl(g, "glTexSubImage2D", &[TEXTURE_2D, 0, 0, 0, 80, 160, RGBA, UNSIGNED_BYTE, px.as_ptr() as u64]);
        let fbo = gen1(g, "glGenFramebuffers");
        gl(g, "glBindFramebuffer", &[FRAMEBUFFER, fbo as u64]);
        gl(g, "glFramebufferTexture2D", &[FRAMEBUFFER, COLOR_ATTACHMENT0, TEXTURE_2D, to as u64, 0]);
        draw_shown(g, prog, fbo, from, (80, 160), (80, 160));
        let e = gl(g, "glGetError", &[]);
        let mut out = vec![0u8; 80 * 160 * 4];
        gl(g, "glReadPixels", &[0, 0, 80, 160, RGBA, UNSIGNED_BYTE, out.as_mut_ptr() as u64]);
        // (GL's rows go up.)
        let at = |x: usize, y: usize| <[u8; 4]>::try_from(&out[((159 - y) * 80 + x) * 4..][..4]).unwrap();
        assert_eq!((at(40, 20), at(40, 140), e), ([255, 0, 0, 255], [0, 0, 255, 255], 0));
        let rim = crate::frame::RIM_COLOR.to_be_bytes();
        assert_eq!(at(0, 0), [rim[1], rim[2], rim[3], 255], "a round corner");
    }
}
