//! The host's OpenGL ES, for [`crate::gpu`]: on Windows, Google's ANGLE
//! (`libEGL.dll`, `libGLESv2.dll`; OpenGL ES 3 on Direct3D 11, the
//! approach Chrome and Google's Android Emulator take). HyperFluid loads
//! ANGLE from the folder `HF_ANGLE_DIR` names, or from beside `hf.exe`.
//! `HF_GPU_BACKEND` picks ANGLE's backend: `d3d11` (the default), `warp`
//! (Direct3D's software renderer: no GPU needed), `vulkan` or `d3d9`.
//! `HF_GPU_CARD` names a graphics card for `d3d11`, by its LUID in hex.
//!
//! One window shows posted frames; every guest context is an EGL context
//! sharing the root's objects, current on a small pbuffer (guest window
//! surfaces are framebuffers on color buffer textures, see
//! [`crate::gles`]). GL functions are looked up by name and called with
//! the guest's arguments. Without ANGLE ([`Gl::new`] gives `None`) the
//! renderer answers without drawing.

#[cfg(windows)]
pub use win::{call, pump, wait, Gl};

#[cfg(not(windows))]
pub struct Gl;

#[cfg(not(windows))]
impl Gl {
    pub fn new() -> Option<Gl> {
        None
    }
}

#[cfg(not(windows))]
pub fn pump() {}

#[cfg(not(windows))]
pub fn wait(ns: u64) {
    std::thread::sleep(std::time::Duration::from_nanos(ns));
}

#[cfg(windows)]
mod win {
    use crate::input::{self, Host};
    use std::collections::HashMap;
    use std::ffi::c_void;

    type Handle = *mut c_void;

    #[repr(C)]
    struct WndClass {
        style: u32,
        proc_: unsafe extern "system" fn(Handle, u32, usize, isize) -> isize,
        cls_extra: i32,
        wnd_extra: i32,
        instance: Handle,
        icon: Handle,
        cursor: Handle,
        background: Handle,
        menu: *const u16,
        name: *const u16,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Msg {
        hwnd: usize,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        pt: [i32; 2],
        private: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Rect {
        l: i32,
        t: i32,
        r: i32,
        b: i32,
    }

    #[repr(C)]
    struct TrackMouse {
        size: u32,
        flags: u32,
        hwnd: Handle,
        hover: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> Handle;
        fn LoadLibraryExW(name: *const u16, file: Handle, flags: u32) -> Handle;
        fn GetProcAddress(m: Handle, name: *const u8) -> *const c_void;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterClassW(c: *const WndClass) -> u16;
        fn CreateWindowExW(ex: u32, cls: *const u16, title: *const u16, style: u32, x: i32, y: i32, w: i32, h: i32, parent: Handle, menu: Handle, inst: Handle, param: *mut c_void) -> Handle;
        fn DefWindowProcW(h: Handle, m: u32, w: usize, l: isize) -> isize;
        fn ShowWindow(h: Handle, cmd: i32) -> i32;
        fn PeekMessageW(m: *mut Msg, h: Handle, a: u32, b: u32, remove: u32) -> i32;
        fn TranslateMessage(m: *const Msg) -> i32;
        fn DispatchMessageW(m: *const Msg) -> isize;
        fn GetClientRect(h: Handle, r: *mut Rect) -> i32;
        fn GetWindowRect(h: Handle, r: *mut Rect) -> i32;
        fn GetSystemMetrics(index: i32) -> i32;
        fn LoadCursorW(inst: Handle, name: usize) -> Handle;
        fn SetCapture(h: Handle) -> Handle;
        fn GetKeyState(key: i32) -> i16;
        fn ReleaseCapture() -> i32;
        fn SetCursor(c: Handle) -> Handle;
        fn TrackMouseEvent(t: *mut TrackMouse) -> i32;
        fn ScreenToClient(h: Handle, p: *mut [i32; 2]) -> i32;
        fn MsgWaitForMultipleObjectsEx(n: u32, handles: *const Handle, ms: u32, wake: u32, flags: u32) -> u32;
        fn AdjustWindowRect(r: *mut Rect, style: u32, menu: i32) -> i32;
    }

    #[link(name = "winmm")]
    unsafe extern "system" {
        fn timeBeginPeriod(ms: u32) -> u32;
    }

    /// Give the display window's messages to [`wndproc`].
    pub fn pump() {
        let mut m = Msg::default();
        unsafe {
            while PeekMessageW(&mut m, std::ptr::null_mut(), 0, 0, 1) != 0 {
                TranslateMessage(&m);
                DispatchMessageW(&m);
            }
        }
    }

    /// Wait for `ns` (less what is under a ms), or until the window has a
    /// message.
    /// (Or the internet has something: see [`crate::inet`].)
    pub fn wait(ns: u64) {
        static FINE: std::sync::Once = std::sync::Once::new();
        // (Waits are 16 ms steps otherwise: too coarse for 60 frames a second.)
        FINE.call_once(|| unsafe {
            timeBeginPeriod(1);
        });
        let ms = (ns / 1_000_000).min(1000) as u32;
        if ms > 0 {
            let net = crate::inet::event();
            // (The network's first, then that a processor stopped.)
            let mut list = [crate::hv::done_event(); 2];
            let mut n = 1;
            if let Some(e) = net {
                list[0] = e;
                n = 2;
            }
            unsafe {
                // Taken here, the event is set again for `inet::poll`.
                if MsgWaitForMultipleObjectsEx(n, list.as_ptr(), ms, 0x04ff, 4) == 0 && n == 2 {
                    crate::inet::happened();
                }
            } // QS_ALLINPUT, MWMO_INPUTAVAILABLE
        }
    }

    /// Where Android's screen is in the window: left, top, width, height.
    fn screen(h: Handle) -> [i32; 4] {
        let mut r = Rect::default();
        unsafe { GetClientRect(h, &mut r) };
        let d = crate::device::current();
        crate::device::fit(d.width, d.height, (r.r - r.l, r.b - r.t))
    }

    /// WM_SIZING: the window keeps the screen's shape. `edge` is dragged.
    fn sizing(h: Handle, edge: usize, r: &mut Rect) {
        let (mut all, mut inner) = (Rect::default(), Rect::default());
        unsafe {
            GetWindowRect(h, &mut all);
            GetClientRect(h, &mut inner);
        }
        let frame = (all.r - all.l - inner.r, all.b - all.t - inner.b);
        let tallest = unsafe { GetSystemMetrics(79) }; // SM_CYVIRTUALSCREEN
        let (w, hh) = crate::device::shaped(crate::device::current(), r.r - r.l, r.b - r.t, frame, matches!(edge, 3 | 6), tallest);
        // The opposite edges stay.
        if matches!(edge, 1 | 4 | 7) {
            r.l = r.r - w;
        } else {
            r.r = r.l + w;
        }
        if matches!(edge, 3..=5) {
            r.t = r.b - hh;
        } else {
            r.b = r.t + hh;
        }
    }

    /// The mouse's messages in desktop mode, where Android has a mouse of
    /// its own. `None`: not one of them.
    fn mouse(h: Handle, m: u32, w: usize, l: isize) -> Option<isize> {
        thread_local! {
            /// Windows will tell when the cursor leaves.
            static TRACKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        let track = || {
            let mut t = TrackMouse { size: size_of::<TrackMouse>() as u32, flags: 2, hwnd: h, hover: 0 }; // TME_LEAVE
            TRACKED.set(unsafe { TrackMouseEvent(&mut t) } != 0);
        };
        let spot = |at: [i32; 2]| {
            let [x, y, w, h] = screen(h);
            input::Spot { at: [at[0] - x, at[1] - y], of: [w, h] }
        };
        let point = [l as i16 as i32, (l >> 16) as i16 as i32];
        let side = if w >> 16 & 1 != 0 { input::BTN_SIDE } else { input::BTN_EXTRA };
        let (button, down) = match m {
            0x0201 | 0x0203 => (input::BTN_LEFT, true), // WM_LBUTTONDOWN, WM_LBUTTONDBLCLK
            0x0202 => (input::BTN_LEFT, false),
            0x0204 | 0x0206 => (input::BTN_RIGHT, true),
            0x0205 => (input::BTN_RIGHT, false),
            0x0207 | 0x0209 => (input::BTN_MIDDLE, true),
            0x0208 => (input::BTN_MIDDLE, false),
            0x020b | 0x020d => (side, true), // WM_XBUTTONDOWN
            0x020c => (side, false),
            0x0200 => {
                // WM_MOUSEMOVE
                if !TRACKED.get() {
                    track();
                }
                input::post(Host::MouseMove(spot(point)));
                return Some(0);
            }
            0x020a | 0x020e => {
                // WM_MOUSEWHEEL, WM_MOUSEHWHEEL, at a point on the screen
                let mut p = point;
                unsafe { ScreenToClient(h, &mut p) };
                let n = (w >> 16) as i16 as i32;
                input::post(if m == 0x020a { Host::Scroll(0, n, spot(p)) } else { Host::Scroll(n, 0, spot(p)) });
                return Some(0);
            }
            0x02a3 => {
                // WM_MOUSELEAVE
                TRACKED.set(false);
                input::post(Host::MouseLeave);
                return Some(0);
            }
            0x0215 => {
                // WM_CAPTURECHANGED (our own ReleaseCapture sends it too)
                input::post(Host::MouseLost);
                return Some(0);
            }
            0x0020 if l & 0xffff == 1 && input::hides_cursor() => {
                // WM_SETCURSOR over the client area
                unsafe { SetCursor(std::ptr::null_mut()) };
                return Some(1);
            }
            _ => return None,
        };
        input::post(Host::Button(button, down, spot(point)));
        if down {
            // Moves and the release come here wherever the cursor goes.
            unsafe { SetCapture(h) };
        } else if w & 0x73 == 0 {
            // No button is left. (If the cursor is outside by now, this
            // tracking ends at once with a WM_MOUSELEAVE.)
            unsafe { ReleaseCapture() };
            track();
        }
        // (Windows wants 1 for the side buttons.)
        Some((m >= 0x020b) as isize)
    }

    unsafe extern "system" fn wndproc(h: Handle, m: u32, w: usize, l: isize) -> isize {
        if input::desktop() {
            if let Some(r) = mouse(h, m, w, l) {
                return r;
            }
        }
        // A point in the window as fractions of the display.
        let place = |p: [i32; 2]| {
            let [x, y, w, h] = screen(h);
            ((p[0] - x) as f32 / w as f32, (p[1] - y) as f32 / h as f32)
        };
        let point = [l as i16 as i32, (l >> 16) as i16 as i32];
        match m {
            0x0201 | 0x0203 => {
                // WM_LBUTTONDOWN, and the second click of a double one
                let (x, y) = place(point);
                // (Not on the black beside the screen.)
                if (0.0..1.0).contains(&x) && (0.0..1.0).contains(&y) {
                    unsafe { SetCapture(h) };
                    input::post(Host::Down(x, y));
                }
            }
            0x0200 if w & 1 != 0 => {
                // WM_MOUSEMOVE with the left button down
                let (x, y) = place(point);
                input::post(Host::Move(x, y));
            }
            0x0200 => {}
            0x0202 => {
                unsafe { ReleaseCapture() };
                input::post(Host::Up);
            }
            0x0204 => input::post(input::BACK), // the right button
            0x0205 => input::post(input::BACK_UP),
            0x0207 => input::post(input::HOME), // the middle one
            0x0208 => input::post(input::HOME_UP),
            0x020a => {
                // WM_MOUSEWHEEL, at a point on the screen
                let mut p = point;
                unsafe { ScreenToClient(h, &mut p) };
                let (x, y) = place(p);
                input::post(Host::Wheel((w >> 16) as i16 as f32 / 120.0, x, y));
            }
            0x0100 if w == 0x7b && unsafe { GetKeyState(0x11) } < 0 => input::ask_dump(), // Ctrl+F12
            0x8000 => input::ask_dump(), // WM_APP, for scripts
            // Alt+F4 closes the window; every other key is the guest's.
            0x0104 if w == 0x73 => return unsafe { DefWindowProcW(h, m, w, l) },
            0x0100 | 0x0101 | 0x0104 | 0x0105 => {
                // WM_(SYS)KEYDOWN, WM_(SYS)KEYUP
                if let Some(k) = input::key_code((l >> 16) as u8, l >> 24 & 1 != 0) {
                    input::post(Host::Key(k, m & 1 == 0));
                }
            }
            0x0008 => {
                // WM_KILLFOCUS
                input::post(Host::Release);
                if input::desktop() {
                    unsafe { ReleaseCapture() };
                }
            }
            0x0214 => {
                sizing(h, w, unsafe { &mut *(l as *mut Rect) });
                return 1;
            }
            0x0010 => input::post(Host::Close),   // WM_CLOSE: the run ends
            _ => return unsafe { DefWindowProcW(h, m, w, l) },
        }
        0
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
    const EGL_NONE: i32 = 0x3038;

    type GetPlatformDisplay = unsafe extern "system" fn(u32, Handle, *const i32) -> Handle;
    type Initialize = unsafe extern "system" fn(Handle, *mut i32, *mut i32) -> u32;
    type ChooseConfig = unsafe extern "system" fn(Handle, *const i32, *mut Handle, i32, *mut i32) -> u32;
    type CreateContext = unsafe extern "system" fn(Handle, Handle, Handle, *const i32) -> Handle;
    type CreatePbuffer = unsafe extern "system" fn(Handle, Handle, *const i32) -> Handle;
    type CreateWindowSurface = unsafe extern "system" fn(Handle, Handle, Handle, *const i32) -> Handle;
    type MakeCurrent = unsafe extern "system" fn(Handle, Handle, Handle, Handle) -> u32;
    type DestroyContext = unsafe extern "system" fn(Handle, Handle) -> u32;
    type SwapBuffers = unsafe extern "system" fn(Handle, Handle) -> u32;
    type SwapInterval = unsafe extern "system" fn(Handle, i32) -> u32;
    type GetProc = unsafe extern "system" fn(*const u8) -> *const c_void;

    type BlobSet = unsafe extern "system" fn(*const u8, isize, *const u8, isize);
    type BlobGet = unsafe extern "system" fn(*const u8, isize, *mut u8, isize) -> isize;
    type SetBlobCache = unsafe extern "system" fn(Handle, BlobSet, BlobGet);

    /// ANGLE has compiled something: keep it (see [`crate::shaders`]).
    unsafe extern "system" fn blob_set(key: *const u8, klen: isize, value: *const u8, vlen: isize) {
        if key.is_null() || value.is_null() || klen <= 0 || vlen <= 0 {
            return;
        }
        // SAFETY: ANGLE's buffers, of these lengths, alive during the call.
        let (k, v) = unsafe { (std::slice::from_raw_parts(key, klen as usize), std::slice::from_raw_parts(value, vlen as usize)) };
        crate::shaders::with(|c| c.set(k, v));
    }

    /// The size of the value for `key` (0: none), copied if it fits.
    unsafe extern "system" fn blob_get(key: *const u8, klen: isize, value: *mut u8, vlen: isize) -> isize {
        if key.is_null() || klen <= 0 {
            return 0;
        }
        // SAFETY: as in `blob_set`.
        let k = unsafe { std::slice::from_raw_parts(key, klen as usize) };
        crate::shaders::with(|c| {
            let Some(v) = c.get(k) else { return 0 };
            if !value.is_null() && v.len() as isize <= vlen {
                // SAFETY: the buffer holds `vlen` bytes.
                unsafe { std::ptr::copy_nonoverlapping(v.as_ptr(), value, v.len()) };
            }
            v.len() as isize
        })
        .unwrap_or(0)
    }

    struct Egl {
        initialize: Initialize,
        choose_config: ChooseConfig,
        create_context: CreateContext,
        create_pbuffer: CreatePbuffer,
        create_window_surface: CreateWindowSurface,
        make_current: MakeCurrent,
        destroy_context: DestroyContext,
        swap_buffers: SwapBuffers,
        swap_interval: SwapInterval,
        get_proc: GetProc,
    }

    /// The host GL: ANGLE's display, contexts and functions, and the window.
    pub struct Gl {
        hwnd: Handle,
        egl: Egl,
        gles: Handle,
        dpy: Handle,
        config: Handle,
        /// A 1x1 pbuffer every context is current on, and the window's surface.
        pbuffer: Handle,
        window: Handle,
        /// The root context (every other context shares its objects).
        pub root: Handle,
        current: Handle,
        procs: HashMap<String, usize>,
        shown: bool,
        /// The window's size when it was last drawn.
        pub drawn: (i32, i32),
    }

    /// ANGLE's folder: `HF_ANGLE_DIR`, else beside the running program.
    fn angle_dir() -> Option<std::path::PathBuf> {
        if let Some(d) = std::env::var_os("HF_ANGLE_DIR") {
            return Some(d.into());
        }
        std::env::current_exe().ok()?.parent().map(|p| p.to_path_buf())
    }

    fn load(dir: &std::path::Path, name: &str) -> Handle {
        // LOAD_WITH_ALTERED_SEARCH_PATH: its own dependencies come from its folder.
        let p = wide(&dir.join(name).to_string_lossy());
        unsafe { LoadLibraryExW(p.as_ptr(), std::ptr::null_mut(), 0x8) }
    }

    impl Gl {
        pub fn new() -> Option<Gl> {
            let dir = angle_dir()?;
            let (egl_dll, gles) = (load(&dir, "libEGL.dll"), load(&dir, "libGLESv2.dll"));
            if egl_dll.is_null() || gles.is_null() {
                if std::env::var_os("HF_GPU").is_some() {
                    eprintln!("[gpu] no ANGLE in {} (set HF_ANGLE_DIR to a folder with libEGL.dll and libGLESv2.dll)", dir.display());
                }
                return None;
            }
            #[allow(clippy::missing_transmute_annotations)]
            unsafe {
                macro_rules! sym {
                    ($name:literal) => {{
                        let p = GetProcAddress(egl_dll, concat!($name, "\0").as_ptr());
                        if p.is_null() {
                            return None;
                        }
                        std::mem::transmute::<*const c_void, _>(p)
                    }};
                }
                let egl = Egl {
                    initialize: sym!("eglInitialize"),
                    choose_config: sym!("eglChooseConfig"),
                    create_context: sym!("eglCreateContext"),
                    create_pbuffer: sym!("eglCreatePbufferSurface"),
                    create_window_surface: sym!("eglCreateWindowSurface"),
                    make_current: sym!("eglMakeCurrent"),
                    destroy_context: sym!("eglDestroyContext"),
                    swap_buffers: sym!("eglSwapBuffers"),
                    swap_interval: sym!("eglSwapInterval"),
                    get_proc: sym!("eglGetProcAddress"),
                };
                let get_platform_display: GetPlatformDisplay = sym!("eglGetPlatformDisplayEXT");
                // EGL_PLATFORM_ANGLE_TYPE_ANGLE, and for WARP the device type.
                let backend = std::env::var("HF_GPU_BACKEND").unwrap_or_default();
                let attrs: Vec<i32> = match backend.as_str() {
                    "vulkan" => vec![0x3203, 0x3450, EGL_NONE],
                    "d3d9" => vec![0x3203, 0x3207, EGL_NONE],
                    "warp" => vec![0x3203, 0x3208, 0x3209, 0x320B, EGL_NONE],
                    _ => {
                        let card = std::env::var("HF_GPU_CARD").ok().and_then(|c| u64::from_str_radix(&c, 16).ok());
                        // EGL_PLATFORM_ANGLE_D3D_LUID_HIGH_ANGLE, _LOW_ANGLE
                        let card = card.map_or(vec![], |c| vec![0x34a0, (c >> 32) as i32, 0x34a1, c as i32]);
                        [vec![0x3203, 0x3208], card, vec![EGL_NONE]].concat()
                    }
                };
                let dpy = get_platform_display(0x3202, std::ptr::null_mut(), attrs.as_ptr());
                let (mut ma, mut mi) = (0, 0);
                if dpy.is_null() || (egl.initialize)(dpy, &mut ma, &mut mi) == 0 {
                    return None;
                }
                let blobs = (egl.get_proc)(c"eglSetBlobCacheFuncsANDROID".as_ptr() as *const u8);
                if !blobs.is_null() && crate::shaders::active() {
                    let f: SetBlobCache = std::mem::transmute(blobs);
                    f(dpy, blob_set, blob_get);
                }
                // ES 3, window and pbuffer, RGBA8 with depth and stencil.
                let want = [0x3040, 0x40, 0x3033, 0x5, 0x3024, 8, 0x3023, 8, 0x3022, 8, 0x3021, 8, 0x3025, 24, 0x3026, 8, EGL_NONE];
                let mut config = std::ptr::null_mut();
                let mut n = 0;
                if (egl.choose_config)(dpy, want.as_ptr(), &mut config, 1, &mut n) == 0 || n == 0 {
                    return None;
                }
                let pbuffer = (egl.create_pbuffer)(dpy, config, [0x3057, 1, 0x3056, 1, EGL_NONE].as_ptr());
                let root = (egl.create_context)(dpy, config, std::ptr::null_mut(), [0x3098, 3, EGL_NONE].as_ptr());
                if pbuffer.is_null() || root.is_null() || (egl.make_current)(dpy, pbuffer, pbuffer, root) == 0 {
                    return None;
                }
                // The display window (shown on the first posted frame), in
                // the display's shape, which it keeps when resized.
                let inst = GetModuleHandleW(std::ptr::null());
                let cls = wide("HyperFluidDisplay");
                let wc = WndClass { style: 0x20, proc_: wndproc, cls_extra: 0, wnd_extra: 0, instance: inst, icon: std::ptr::null_mut(), cursor: LoadCursorW(std::ptr::null_mut(), 32512), // the arrow
                    background: std::ptr::null_mut(), menu: std::ptr::null(), name: cls.as_ptr() };
                RegisterClassW(&wc);
                let (w, h) = crate::device::current().window_size(GetSystemMetrics(0).max(640) as u32, GetSystemMetrics(1).max(640) as u32); // SM_CXSCREEN, SM_CYSCREEN
                let mut r = Rect { l: 0, t: 0, r: w as i32, b: h as i32 };
                AdjustWindowRect(&mut r, WS_OVERLAPPEDWINDOW, 0);
                let title = wide(&std::env::var("HF_TITLE").unwrap_or_else(|_| "HyperFluid".into()));
                let hwnd = CreateWindowExW(0, cls.as_ptr(), title.as_ptr(), WS_OVERLAPPEDWINDOW, 100, 50, r.r - r.l, r.b - r.t, std::ptr::null_mut(), std::ptr::null_mut(), inst, std::ptr::null_mut());
                let window = if hwnd.is_null() { std::ptr::null_mut() } else { (egl.create_window_surface)(dpy, config, hwnd, [EGL_NONE].as_ptr()) };
                Some(Gl { hwnd, egl, gles, dpy, config, pbuffer, window, root, current: root, procs: HashMap::new(), shown: false, drawn: (0, 0) })
            }
        }

        /// A new ES 3 context sharing the root's objects.
        pub fn create_context(&mut self) -> Handle {
            unsafe { (self.egl.create_context)(self.dpy, self.config, self.root, [0x3098, 3, EGL_NONE].as_ptr()) }
        }

        // `c` is an opaque EGL handle, given to EGL and never dereferenced.
        #[allow(clippy::not_unsafe_ptr_arg_deref)]
        pub fn delete_context(&mut self, c: Handle) {
            if c.is_null() || c == self.root {
                return;
            }
            if self.current == c {
                self.make_current(self.root);
            }
            unsafe { (self.egl.destroy_context)(self.dpy, c) };
        }

        pub fn current(&self) -> Handle {
            self.current
        }

        pub fn make_current(&mut self, c: Handle) {
            let c = if c.is_null() { self.root } else { c };
            if self.current != c {
                unsafe { (self.egl.make_current)(self.dpy, self.pbuffer, self.pbuffer, c) };
                self.current = c;
            }
        }

        /// A GL function by name (with the `OES`/`EXT` suffix dropped if
        /// ANGLE only has the core name); 0 if there is none.
        pub fn proc_(&mut self, name: &str) -> usize {
            if let Some(&p) = self.procs.get(name) {
                return p;
            }
            let mut p = self.lookup(name);
            for suffix in ["OES", "EXT", "KHR"] {
                if p == 0 {
                    if let Some(base) = name.strip_suffix(suffix) {
                        p = self.lookup(base);
                    }
                }
            }
            self.procs.insert(name.to_string(), p);
            p
        }

        fn lookup(&self, name: &str) -> usize {
            let c = std::ffi::CString::new(name).unwrap();
            unsafe {
                let p = GetProcAddress(self.gles, c.as_ptr() as *const u8) as usize;
                if p != 0 {
                    return p;
                }
                (self.egl.get_proc)(c.as_ptr() as *const u8) as usize
            }
        }

        /// Draw to the window next: the root context on the window surface
        /// (its framebuffer 0). Returns false if there is no window.
        pub fn begin_present(&mut self) -> bool {
            if self.window.is_null() {
                return false;
            }
            unsafe {
                (self.egl.make_current)(self.dpy, self.window, self.window, self.root);
                // Don't wait for the monitor's vsync: every guest process
                // runs on this thread, and the guest paces its own frames.
                (self.egl.swap_interval)(self.dpy, 0);
            }
            self.current = std::ptr::null_mut();
            true
        }

        /// Show what was drawn (and the window, on the first frame).
        pub fn present(&mut self) {
            unsafe {
                if !self.shown && std::env::var("HF_DISPLAY").map_or(true, |v| v != "0") {
                    ShowWindow(self.hwnd, 5);
                    self.shown = true;
                }
                input::window(self.shown);
                (self.egl.swap_buffers)(self.dpy, self.window);
            }
            self.make_current(self.root);
            pump();
        }

        /// Has the window another size than what was drawn last?
        pub fn resized(&self) -> bool {
            let now = self.window_size();
            self.shown && now != self.drawn && now.0 > 0 && now.1 > 0
        }

        /// The window's drawable size.
        pub fn window_size(&self) -> (i32, i32) {
            let mut r = Rect::default();
            unsafe { GetClientRect(self.hwnd, &mut r) };
            (r.r - r.l, r.b - r.t)
        }
    }

    /// Call GL function `f` with up to 16 arguments; `floats` has bit k set
    /// when argument k (of the first four, which Windows passes in
    /// registers) is a float. Later arguments go on the stack, where a
    /// float is its bits in the slot's low half.
    ///
    /// # Safety
    /// `f` must be a GL function taking at most 16 arguments of these kinds,
    /// with any pointers valid for the call.
    pub unsafe fn call(f: usize, a: &[u64; 16], floats: u8) -> u64 {
        trait Arg {
            fn of(x: u64) -> Self;
        }
        impl Arg for u64 {
            fn of(x: u64) -> u64 {
                x
            }
        }
        impl Arg for f32 {
            fn of(x: u64) -> f32 {
                f32::from_bits(x as u32)
            }
        }
        type U = u64;
        macro_rules! go {
            ($t0:ty, $t1:ty, $t2:ty, $t3:ty) => {{
                let g: extern "system" fn($t0, $t1, $t2, $t3, U, U, U, U, U, U, U, U, U, U, U, U) -> u64 = unsafe { std::mem::transmute(f) };
                g(<$t0>::of(a[0]), <$t1>::of(a[1]), <$t2>::of(a[2]), <$t3>::of(a[3]), a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15])
            }};
        }
        match floats & 15 {
            0 => go!(U, U, U, U),
            1 => go!(f32, U, U, U),
            2 => go!(U, f32, U, U),
            3 => go!(f32, f32, U, U),
            4 => go!(U, U, f32, U),
            5 => go!(f32, U, f32, U),
            6 => go!(U, f32, f32, U),
            7 => go!(f32, f32, f32, U),
            8 => go!(U, U, U, f32),
            9 => go!(f32, U, U, f32),
            10 => go!(U, f32, U, f32),
            11 => go!(f32, f32, U, f32),
            12 => go!(U, U, f32, f32),
            13 => go!(f32, U, f32, f32),
            14 => go!(U, f32, f32, f32),
            _ => go!(f32, f32, f32, f32),
        }
    }
}
