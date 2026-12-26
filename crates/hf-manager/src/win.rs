//! What the manager needs of Windows: a window, drawing (GDI+), pickers,
//! graphics cards and processes.

#![allow(clippy::too_many_arguments)]

use std::ffi::{c_void, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;

pub type Handle = *mut c_void;
pub type WndProc = unsafe extern "system" fn(Handle, u32, usize, isize) -> isize;

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct Rect {
    pub l: i32,
    pub t: i32,
    pub r: i32,
    pub b: i32,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    pub fn has(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

#[repr(C)]
struct WndClass {
    style: u32,
    proc_: WndProc,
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
struct Msg {
    hwnd: Handle,
    message: u32,
    w: usize,
    l: isize,
    time: u32,
    pt: [i32; 2],
    private: u32,
}

#[repr(C)]
struct Paint {
    hdc: Handle,
    erase: i32,
    rect: Rect,
    restore: i32,
    update: i32,
    reserved: [u8; 32],
}

#[repr(C)]
struct BrowseInfo {
    owner: Handle,
    root: Handle,
    name: *mut u16,
    title: *const u16,
    flags: u32,
    callback: Handle,
    param: isize,
    image: i32,
}

#[repr(C)]
struct FileOp {
    hwnd: Handle,
    func: u32,
    from: *const u16,
    to: *const u16,
    flags: u16,
    aborted: i32,
    mappings: Handle,
    title: *const u16,
}

#[repr(C)]
#[derive(Default)]
struct MemoryStatus {
    length: u32,
    load: u32,
    total: u64,
    free: u64,
    rest: [u64; 5],
}

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassW(c: *const WndClass) -> u16;
    fn CreateWindowExW(ex: u32, cls: *const u16, title: *const u16, style: u32, x: i32, y: i32, w: i32, h: i32, parent: Handle, menu: Handle, inst: Handle, param: Handle) -> Handle;
    pub fn DefWindowProcW(h: Handle, m: u32, w: usize, l: isize) -> isize;
    fn GetMessageW(m: *mut Msg, h: Handle, a: u32, b: u32) -> i32;
    fn TranslateMessage(m: *const Msg) -> i32;
    fn DispatchMessageW(m: *const Msg) -> isize;
    pub fn PostQuitMessage(code: i32);
    fn GetClientRect(h: Handle, r: *mut Rect) -> i32;
    fn BeginPaint(h: Handle, p: *mut Paint) -> Handle;
    fn EndPaint(h: Handle, p: *const Paint) -> i32;
    fn InvalidateRect(h: Handle, r: *const Rect, erase: i32) -> i32;
    fn SetTimer(h: Handle, id: usize, ms: u32, f: Handle) -> usize;
    fn CreateIcon(inst: Handle, w: i32, h: i32, planes: u8, bits: u8, and: *const u8, xor: *const u8) -> Handle;
    fn LoadCursorW(inst: Handle, name: usize) -> Handle;
    fn SetCursor(c: Handle) -> Handle;
    fn SetProcessDpiAwarenessContext(c: isize) -> i32;
    fn GetDpiForWindow(h: Handle) -> u32;
    fn GetDpiForSystem() -> u32;
    fn MessageBoxW(h: Handle, text: *const u16, title: *const u16, flags: u32) -> i32;
    fn EnumWindows(f: unsafe extern "system" fn(Handle, isize) -> i32, p: isize) -> i32;
    fn GetWindowThreadProcessId(h: Handle, pid: *mut u32) -> u32;
    fn GetClassNameW(h: Handle, b: *mut u16, n: i32) -> i32;
    fn PostMessageW(h: Handle, m: u32, w: usize, l: isize) -> i32;
    fn IsWindowVisible(h: Handle) -> i32;
    fn SetForegroundWindow(h: Handle) -> i32;
    fn AllowSetForegroundWindow(pid: u32) -> i32;
    fn GetPropW(h: Handle, name: *const u16) -> Handle;
    fn ShowWindow(h: Handle, cmd: i32) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(dc: Handle) -> Handle;
    fn CreateCompatibleBitmap(dc: Handle, w: i32, h: i32) -> Handle;
    fn SelectObject(dc: Handle, o: Handle) -> Handle;
    fn DeleteObject(o: Handle) -> i32;
    fn DeleteDC(dc: Handle) -> i32;
    fn BitBlt(to: Handle, x: i32, y: i32, w: i32, h: i32, from: Handle, sx: i32, sy: i32, op: u32) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> Handle;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn CloseHandle(h: Handle) -> i32;
    fn GetProcessTimes(h: Handle, made: *mut u64, ended: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
    fn K32GetProcessMemoryInfo(h: Handle, m: *mut [usize; 9], size: u32) -> i32;
    fn TerminateProcess(h: Handle, code: u32) -> i32;
    fn GetCompressedFileSizeW(name: *const u16, high: *mut u32) -> u32;
    fn GlobalMemoryStatusEx(m: *mut MemoryStatus) -> i32;
    fn GetSystemTimes(idle: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHBrowseForFolderW(i: *mut BrowseInfo) -> Handle;
    fn SHGetPathFromIDListW(list: Handle, path: *mut u16) -> i32;
    fn SHFileOperationW(op: *mut FileOp) -> i32;
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(reserved: Handle, how: u32) -> i32;
    fn CoTaskMemFree(p: Handle);
}

#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmSetWindowAttribute(h: Handle, what: u32, value: *const u32, size: u32) -> i32;
}

#[link(name = "d2d1")]
unsafe extern "system" {
    fn D2D1CreateFactory(threads: u32, id: *const [u32; 4], options: Handle, out: *mut Handle) -> i32;
}

#[link(name = "dwrite")]
unsafe extern "system" {
    fn DWriteCreateFactory(kind: u32, id: *const [u32; 4], out: *mut Handle) -> i32;
}

#[link(name = "dxgi")]
unsafe extern "system" {
    fn CreateDXGIFactory1(id: *const [u32; 4], out: *mut Handle) -> i32;
}

#[link(name = "gdiplus")]
unsafe extern "system" {
    fn GdiplusStartup(token: *mut usize, input: *const [usize; 3], out: Handle) -> i32;
    fn GdipCreateFromHDC(dc: Handle, g: *mut Handle) -> i32;
    fn GdipDeleteGraphics(g: Handle) -> i32;
    fn GdipSetSmoothingMode(g: Handle, mode: i32) -> i32;
    fn GdipCreateSolidFill(color: u32, b: *mut Handle) -> i32;
    fn GdipDeleteBrush(b: Handle) -> i32;
    fn GdipCreatePath(mode: i32, p: *mut Handle) -> i32;
    fn GdipDeletePath(p: Handle) -> i32;
    fn GdipAddPathArc(p: Handle, x: f32, y: f32, w: f32, h: f32, start: f32, sweep: f32) -> i32;
    fn GdipClosePathFigure(p: Handle) -> i32;
    fn GdipFillPath(g: Handle, b: Handle, p: Handle) -> i32;
    fn GdipCreatePen1(color: u32, width: f32, unit: i32, p: *mut Handle) -> i32;
    fn GdipDeletePen(p: Handle) -> i32;
    fn GdipDrawArc(g: Handle, pen: Handle, x: f32, y: f32, w: f32, h: f32, start: f32, sweep: f32) -> i32;
    fn GdipDrawLines(g: Handle, pen: Handle, p: *const [f32; 2], n: i32) -> i32;
    fn GdipFillPolygon(g: Handle, b: Handle, p: *const [f32; 2], n: i32, mode: i32) -> i32;
    fn GdipCreateLineBrush(a: *const [f32; 2], b: *const [f32; 2], from: u32, to: u32, wrap: i32, out: *mut Handle) -> i32;
    fn GdipDrawPath(g: Handle, pen: Handle, p: Handle) -> i32;
    fn GdipSetPixelOffsetMode(g: Handle, mode: i32) -> i32;
    fn GdipFlush(g: Handle, how: i32) -> i32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// The title bar's color, as 0xBBGGRR.
const CAPTION: u32 = 0x24_170f;

/// The program's icon, for its window.
fn icon(inst: Handle) -> Handle {
    const N: usize = 32;
    unsafe { CreateIcon(inst, N as i32, N as i32, 1, 32, vec![0u8; N * N / 8].as_ptr(), crate::logo::pixels(N).as_ptr()) }
}

/// Open the window and serve it until it is closed.
pub fn run(title: &str, w: i32, h: i32, proc_: WndProc) {
    unsafe {
        SetProcessDpiAwarenessContext(-4); // per monitor, version 2
        CoInitializeEx(null_mut(), 2);
        let mut token = 0;
        GdiplusStartup(&mut token, &[1, 0, 0], null_mut());
        let inst = GetModuleHandleW(null_mut());
        let cls = wide("HyperFluidManager");
        RegisterClassW(&WndClass { style: 3, proc_, cls_extra: 0, wnd_extra: 0, instance: inst, icon: icon(inst), cursor: LoadCursorW(null_mut(), 32512), background: null_mut(), menu: null_mut(), name: cls.as_ptr() });
        let k = GetDpiForSystem() as i32;
        let hwnd = CreateWindowExW(0, cls.as_ptr(), wide(title).as_ptr(), 0x10cf_0000, i32::MIN, i32::MIN, w * k / 96, h * k / 96, null_mut(), null_mut(), inst, null_mut());
        // The title bar in the window's own colors (Windows 11; else dark).
        for (what, value) in [(20, 1), (35, CAPTION), (36, 0xf9_f3f1)] {
            DwmSetWindowAttribute(hwnd, what, &value, 4);
        }
        SetTimer(hwnd, 1, 1000, null_mut());
        let mut m: Msg = std::mem::zeroed();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
}

pub fn redraw(h: Handle) {
    unsafe { InvalidateRect(h, null_mut(), 0) };
}

pub fn scale(h: Handle) -> f32 {
    unsafe { GetDpiForWindow(h) as f32 / 96.0 }
}

pub fn hand_cursor() {
    unsafe { SetCursor(LoadCursorW(null_mut(), 32649)) };
}

pub fn ask(h: Handle, text: &str) -> bool {
    // (Yes and No, and No is the default.)
    unsafe { MessageBoxW(h, wide(text).as_ptr(), wide("HyperFluid Manager").as_ptr(), 0x124) == 6 }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// Calls method `$n` of a COM object: its arguments (types and values), and
/// what it returns.
macro_rules! com {
    ($o:expr, $n:expr, ($($t:ty: $v:expr),*) $(-> $r:ty)?) => {{
        let o: Handle = $o;
        let f: unsafe extern "system" fn(Handle $(, $t)*) $(-> $r)? = std::mem::transmute(*(*o.cast::<*const *const c_void>()).add($n));
        f(o $(, $v)*)
    }};
}

/// DirectWrite and Direct2D, for text.
struct Text {
    write: Handle,
    target: Handle,
    /// The fonts there are: for small text, for titles, for icons.
    fonts: [Vec<u16>; 3],
    /// By font, size (in 1/64 pixels), weight and alignment.
    formats: std::collections::HashMap<(usize, u32, u32, u32), Handle>,
}

thread_local!(static WRITER: std::cell::RefCell<Option<Text>> = const { std::cell::RefCell::new(None) });

impl Text {
    unsafe fn new() -> Option<Text> {
        unsafe {
            let (mut write, mut draw, mut target, mut all) = (null_mut(), null_mut(), null_mut(), null_mut());
            // IDWriteFactory, ID2D1Factory
            DWriteCreateFactory(0, &[0xb859_ee5a, 0x4b5b_d838, 0xdc1a_e8a2, 0x48db_937d], &mut write);
            D2D1CreateFactory(0, &[0x0615_2247, 0x465a_6f50, 0x8b11_4592, 0x0760_3bfd], null_mut(), &mut draw);
            if write.is_null() || draw.is_null() {
                return None;
            }
            // CreateDCRenderTarget: BGRA, its alpha ignored (so that text
            // can be ClearType), 96 dpi: sizes are pixels.
            let how: [u32; 7] = [0, 87, 3, 96f32.to_bits(), 96f32.to_bits(), 0, 0];
            com!(draw, 16, (*const u32: how.as_ptr(), *mut Handle: &mut target) -> i32);
            com!(write, 3, (*mut Handle: &mut all, i32: 0) -> i32); // GetSystemFontCollection
            if target.is_null() || all.is_null() {
                return None;
            }
            let first = |names: &[&str]| {
                let there = |n: &&&str| {
                    let (mut at, mut yes) = (0u32, 0i32);
                    com!(all, 5, (*const u16: wide(n).as_ptr(), *mut u32: &mut at, *mut i32: &mut yes) -> i32); // FindFamilyName
                    yes != 0
                };
                wide(names.iter().find(there).unwrap_or(&names[names.len() - 1]))
            };
            // (Windows 11's, or else Windows 10's.)
            let fonts = [first(&["Segoe UI Variable Text", "Segoe UI Variable", "Segoe UI"]), first(&["Segoe UI Variable Display", "Segoe UI Variable", "Segoe UI"]), first(&["Segoe Fluent Icons", "Segoe MDL2 Assets"])];
            Some(Text { write, target, fonts, formats: Default::default() })
        }
    }

    unsafe fn format(&mut self, font: usize, size: f32, weight: u32, align: Align) -> Handle {
        let Text { write, fonts, formats, .. } = self;
        *formats.entry((font, (size * 64.0) as u32, weight, align as u32)).or_insert_with(|| unsafe {
            let mut f = null_mut();
            com!(*write, 15, (*const u16: fonts[font].as_ptr(), Handle: null_mut(), u32: weight, u32: 0, u32: 5, f32: size, *const u16: wide("en-us").as_ptr(), *mut Handle: &mut f) -> i32);
            if !f.is_null() {
                com!(f, 3, (u32: [0, 2, 1][align as usize]) -> i32); // SetTextAlignment
                com!(f, 4, (u32: 2) -> i32); // SetParagraphAlignment: the middle
                com!(f, 5, (u32: 1) -> i32); // SetWordWrapping: none
                let mut dots = null_mut();
                com!(*write, 20, (Handle: f, *mut Handle: &mut dots) -> i32); // CreateEllipsisTrimmingSign
                com!(f, 9, (*const [u32; 3]: &[1, 0, 0], Handle: dots) -> i32); // SetTrimming, by character
            }
            f
        })
    }

    /// Lay out one line in `r` (pixels), draw it if there is somewhere to,
    /// and return its width.
    unsafe fn line(&mut self, s: &str, r: RectF, font: usize, size: f32, weight: u32, align: Align, to: Option<(Handle, u32)>) -> f32 {
        unsafe {
            let format = self.format(font, size, weight, align);
            let (text, mut layout) = (wide(s), null_mut());
            if format.is_null() {
                return 0.0;
            }
            com!(self.write, 18, (*const u16: text.as_ptr(), u32: text.len() as u32 - 1, Handle: format, f32: r.w.max(1.0), f32: r.h.max(1.0), *mut Handle: &mut layout) -> i32);
            if layout.is_null() {
                return 0.0;
            }
            let mut m = [0f32; 9];
            com!(layout, 60, (*mut f32: m.as_mut_ptr()) -> i32); // GetMetrics
            if let Some((dc, color)) = to {
                // Only where the text is: binding copies that part.
                let part = Rect { l: r.x.floor().max(0.0) as i32, t: r.y.floor().max(0.0) as i32, r: (r.x + r.w).ceil() as i32 + 1, b: (r.y + r.h).ceil() as i32 + 1 };
                let c = |k: u32| (color >> k & 255) as f32 / 255.0;
                let mut brush = null_mut();
                let t = self.target;
                if part.r > part.l && part.b > part.t && com!(t, 57, (Handle: dc, *const Rect: &part) -> i32) >= 0 {
                    com!(t, 8, (*const [f32; 4]: &[c(16), c(8), c(0), c(24)], Handle: null_mut(), *mut Handle: &mut brush) -> i32);
                    com!(t, 48, ()); // BeginDraw
                    com!(t, 28, ([f32; 2]: [r.x - part.l as f32, r.y - part.t as f32], Handle: layout, Handle: brush, u32: 2)); // DrawTextLayout, clipped
                    com!(t, 49, (Handle: null_mut(), Handle: null_mut()) -> i32); // EndDraw
                    com!(brush, 2, () -> u32);
                }
            }
            com!(layout, 2, () -> u32);
            m[3]
        }
    }
}

/// Draws in units of 1/96 inch.
pub struct Canvas {
    g: Handle,
    dc: Handle,
    k: f32,
    pub w: f32,
    pub h: f32,
}

/// Draw the window's contents, off screen first.
pub fn paint(h: Handle, draw: impl FnOnce(&Canvas)) {
    unsafe {
        let mut p: Paint = std::mem::zeroed();
        let dc = BeginPaint(h, &mut p);
        let mut r = Rect::default();
        GetClientRect(h, &mut r);
        let (mem, bmp) = (CreateCompatibleDC(dc), CreateCompatibleBitmap(dc, r.r.max(1), r.b.max(1)));
        let old = SelectObject(mem, bmp);
        let mut g = null_mut();
        GdipCreateFromHDC(mem, &mut g);
        GdipSetSmoothingMode(g, 4); // antialiased
        GdipSetPixelOffsetMode(g, 4); // whole units are pixels' edges
        let k = scale(h);
        draw(&Canvas { g, dc: mem, k, w: r.r as f32 / k, h: r.b as f32 / k });
        GdipDeleteGraphics(g);
        BitBlt(dc, 0, 0, r.r, r.b, mem, 0, 0, 0xcc_0020);
        SelectObject(mem, old);
        DeleteObject(bmp);
        DeleteDC(mem);
        EndPaint(h, &p);
    }
}

impl Canvas {
    fn px(&self, r: RectF) -> RectF {
        RectF { x: r.x * self.k, y: r.y * self.k, w: r.w * self.k, h: r.h * self.k }
    }

    fn path(&self, r: RectF, radius: f32) -> Handle {
        let (r, d) = (self.px(r), (radius * 2.0 * self.k).max(0.01));
        let mut p = null_mut();
        unsafe {
            GdipCreatePath(0, &mut p);
            GdipAddPathArc(p, r.x, r.y, d, d, 180.0, 90.0);
            GdipAddPathArc(p, r.x + r.w - d, r.y, d, d, 270.0, 90.0);
            GdipAddPathArc(p, r.x + r.w - d, r.y + r.h - d, d, d, 0.0, 90.0);
            GdipAddPathArc(p, r.x, r.y + r.h - d, d, d, 90.0, 90.0);
            GdipClosePathFigure(p);
        }
        p
    }

    /// Colors are 0xAARRGGBB.
    pub fn fill(&self, r: RectF, radius: f32, color: u32) {
        let (p, mut b) = (self.path(r, radius), null_mut());
        unsafe {
            GdipCreateSolidFill(color, &mut b);
            GdipFillPath(self.g, b, p);
            GdipDeleteBrush(b);
            GdipDeletePath(p);
        }
    }

    pub fn outline(&self, r: RectF, radius: f32, color: u32, width: f32) {
        let (p, mut pen) = (self.path(r, radius), null_mut());
        unsafe {
            GdipCreatePen1(color, width * self.k, 2, &mut pen);
            GdipDrawPath(self.g, pen, p);
            GdipDeletePen(pen);
            GdipDeletePath(p);
        }
    }

    /// A bar that goes from one color to another, left to right.
    pub fn blend(&self, r: RectF, radius: f32, from: u32, to: u32) {
        let (p, q, mut b) = (self.path(r, radius), self.px(r), null_mut());
        unsafe {
            GdipCreateLineBrush(&[q.x - 1.0, 0.0], &[q.x + q.w + 1.0, 0.0], from, to, 3, &mut b);
            GdipFillPath(self.g, b, p);
            GdipDeleteBrush(b);
            GdipDeletePath(p);
        }
    }

    /// Part of a ring, in degrees clockwise from the top.
    pub fn arc(&self, x: f32, y: f32, radius: f32, width: f32, from: f32, sweep: f32, color: u32) {
        let (r, mut pen) = (self.px(RectF { x: x - radius, y: y - radius, w: radius * 2.0, h: radius * 2.0 }), null_mut());
        unsafe {
            GdipCreatePen1(color, width * self.k, 2, &mut pen);
            GdipDrawArc(self.g, pen, r.x, r.y, r.w, r.h, from - 90.0, sweep);
            GdipDeletePen(pen);
        }
    }

    /// A line through points, and what is under it down to `floor`.
    pub fn graph(&self, points: &[(f32, f32)], floor: f32, line: u32, under: u32) {
        let mut p: Vec<[f32; 2]> = points.iter().map(|p| [p.0 * self.k, p.1 * self.k]).collect();
        let (Some(&a), Some(&z)) = (p.first(), p.last()) else { return };
        let (mut pen, mut b) = (null_mut(), null_mut());
        unsafe {
            GdipCreatePen1(line, 1.8 * self.k, 2, &mut pen);
            GdipDrawLines(self.g, pen, p.as_ptr(), p.len() as i32);
            GdipDeletePen(pen);
            p.extend([[z[0], floor * self.k], [a[0], floor * self.k]]);
            GdipCreateSolidFill(under, &mut b);
            GdipFillPolygon(self.g, b, p.as_ptr(), p.len() as i32, 0);
            GdipDeleteBrush(b);
        }
    }

    fn line(&self, s: &str, r: RectF, font: usize, size: f32, weight: u32, align: Align, color: Option<u32>) -> f32 {
        WRITER.with_borrow_mut(|t| unsafe {
            if t.is_none() {
                *t = Text::new();
            }
            GdipFlush(self.g, 1); // what is under it first
            t.as_mut().map_or(0.0, |t| t.line(s, self.px(r), font, size * self.k, weight, align, color.map(|c| (self.dc, c)))) / self.k
        })
    }

    /// One line of text, in the middle of `r`'s height, cut with "…" if it
    /// doesn't fit. Returns its width.
    pub fn text(&self, s: &str, r: RectF, size: f32, bold: bool, color: u32, align: Align) -> f32 {
        self.line(s, r, (size >= 18.0) as usize, size, if bold { 600 } else { 400 }, align, Some(color)).min(r.w)
    }

    /// How wide a text is.
    pub fn width(&self, s: &str, size: f32, bold: bool) -> f32 {
        self.line(s, RectF { x: 0.0, y: 0.0, w: 4000.0, h: 40.0 }, (size >= 18.0) as usize, size, if bold { 600 } else { 400 }, Align::Left, None)
    }

    /// One of Windows' own icons, in the middle of `r`.
    pub fn icon(&self, icon: char, r: RectF, size: f32, color: u32) {
        self.line(icon.encode_utf8(&mut [0; 4]), r, 2, size, 400, Align::Center, Some(color));
    }
}

/// Let the user choose a folder.
pub fn pick_folder(h: Handle, title: &str) -> Option<PathBuf> {
    let title = wide(title);
    let mut path = [0u16; 1024];
    unsafe {
        let mut i = BrowseInfo { owner: h, root: null_mut(), name: null_mut(), title: title.as_ptr(), flags: 0x41 | 0x200, callback: null_mut(), param: 0, image: 0 };
        let list = SHBrowseForFolderW(&mut i);
        if list.is_null() {
            return None;
        }
        let ok = SHGetPathFromIDListW(list, path.as_mut_ptr()) != 0;
        CoTaskMemFree(list);
        ok.then(|| OsString::from_wide(path.split(|&c| c == 0).next().unwrap()).into())
    }
}

/// Move a folder to the Recycle Bin. False if it is still there.
pub fn recycle(h: Handle, dir: &Path) -> bool {
    let from: Vec<u16> = dir.as_os_str().encode_wide().chain([0, 0]).collect();
    // FO_DELETE; FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_WANTNUKEWARNING
    let mut op = FileOp { hwnd: h, func: 3, from: from.as_ptr(), to: null_mut(), flags: 0x40 | 0x10 | 0x4000, aborted: 0, mappings: null_mut(), title: null_mut() };
    unsafe { SHFileOperationW(&mut op) };
    !dir.exists()
}

/// What a file takes on the disk (disks of phones are mostly empty).
pub fn file_size(path: &Path) -> u64 {
    let name = wide(&path.to_string_lossy());
    let mut high = 0;
    let low = unsafe { GetCompressedFileSizeW(name.as_ptr(), &mut high) };
    if (low, high) == (u32::MAX, 0) { 0 } else { (high as u64) << 32 | low as u64 }
}

/// The PC's memory, in GB (rounded up).
pub fn ram_gb() -> u32 {
    let mut m = MemoryStatus { length: 64, ..Default::default() };
    unsafe { GlobalMemoryStatusEx(&mut m) };
    m.total.div_ceil(1 << 30) as u32
}

/// The PC's memory that programs can still have, in bytes.
pub fn free_ram() -> u64 {
    let mut m = MemoryStatus { length: 64, ..Default::default() };
    unsafe { GlobalMemoryStatusEx(&mut m) };
    m.free
}

/// How long its processors were idle, and all the time there was.
pub fn pc_times() -> (u64, u64) {
    let (mut idle, mut kernel, mut user) = (0, 0, 0);
    // (The kernel's time has the idle time in it.)
    unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
    (idle, kernel + user)
}

/// The graphics cards: name, and the number Windows gave it this time.
pub fn cards() -> Vec<(String, u64)> {
    // IDXGIFactory1 {770aae78-f26f-4dba-a829-253c83d1b387}
    const FACTORY: [u32; 4] = [0x770a_ae78, 0x4dba_f26f, 0x3c25_29a8, 0x87b3_d183];
    type EnumAdapters1 = unsafe extern "system" fn(Handle, u32, *mut Handle) -> i32;
    type GetDesc1 = unsafe extern "system" fn(Handle, *mut u8) -> i32;
    type Release = unsafe extern "system" fn(Handle) -> u32;
    /// A COM object's method.
    unsafe fn method(o: Handle, n: usize) -> *const c_void {
        unsafe { *(*o.cast::<*const *const c_void>()).add(n) }
    }
    let mut v: Vec<(String, u64)> = Vec::new();
    unsafe {
        let mut f = null_mut();
        if CreateDXGIFactory1(&FACTORY, &mut f) < 0 {
            return v;
        }
        let next: EnumAdapters1 = std::mem::transmute(method(f, 12));
        for k in 0.. {
            let mut a = null_mut();
            if next(f, k, &mut a) < 0 {
                break;
            }
            // DXGI_ADAPTER_DESC1: name[128], 4 ids, 3 sizes, LUID at 296,
            // flags at 304 (2: software)
            let mut d = [0u64; 39];
            let desc: GetDesc1 = std::mem::transmute(method(a, 10));
            if desc(a, d.as_mut_ptr().cast()) >= 0 {
                let name = std::slice::from_raw_parts(d.as_ptr().cast::<u16>(), 128);
                let name = String::from_utf16_lossy(name.split(|&c| c == 0).next().unwrap()).trim().to_string();
                if d[38] as u32 & 2 == 0 && !v.iter().any(|c| c.0 == name) {
                    v.push((name, d[37]));
                }
            }
            let release: Release = std::mem::transmute(method(a, 2));
            release(a);
        }
        let release: Release = std::mem::transmute(method(f, 2));
        release(f);
    }
    v
}

/// When a running process was made; `None` if there is none.
pub fn process_time(pid: u32) -> Option<u64> {
    unsafe {
        let h = OpenProcess(0x10_1000, 0, pid); // SYNCHRONIZE, PROCESS_QUERY_LIMITED_INFORMATION
        if h.is_null() {
            return None;
        }
        let mut t = [0u64; 4];
        let p = t.as_mut_ptr();
        let ok = GetProcessTimes(h, p, p.add(1), p.add(2), p.add(3)) != 0 && WaitForSingleObject(h, 0) == 0x102;
        CloseHandle(h);
        ok.then_some(t[0])
    }
}

/// What a process has used: seconds of CPU time, bytes of memory now.
pub fn process_use(pid: u32) -> Option<(f64, u64)> {
    unsafe {
        let h = OpenProcess(0x1000, 0, pid);
        if h.is_null() {
            return None;
        }
        let (mut t, mut m) = ([0u64; 4], [0usize; 9]);
        let p = t.as_mut_ptr();
        // PROCESS_MEMORY_COUNTERS: the working set is its third word.
        let ok = GetProcessTimes(h, p, p.add(1), p.add(2), p.add(3)) != 0 && K32GetProcessMemoryInfo(h, &mut m, 72) != 0;
        CloseHandle(h);
        ok.then_some(((t[2] + t[3]) as f64 / 1e7, m[2] as u64))
    }
}

pub fn end_process(pid: u32) {
    unsafe {
        let h = OpenProcess(1, 0, pid);
        if !h.is_null() {
            TerminateProcess(h, 1);
            CloseHandle(h);
        }
    }
}

/// The visible phone window of a process.
pub fn phone_window(pid: u32) -> Option<Handle> {
    any_window(pid, |h| unsafe { IsWindowVisible(h) } != 0)
}

/// The window of a phone that is paused (it marks it; see hf-core's `frame`).
pub fn kept_window(pid: u32) -> Option<Handle> {
    any_window(pid, |h| !unsafe { GetPropW(h, wide("HyperFluidKept").as_ptr()) }.is_null())
}

fn any_window(pid: u32, fits: fn(Handle) -> bool) -> Option<Handle> {
    unsafe extern "system" fn see(h: Handle, p: isize) -> i32 {
        unsafe {
            let want = &mut *(p as *mut (u32, Handle, fn(Handle) -> bool));
            let (mut pid, mut name) = (0, [0u16; 32]);
            GetWindowThreadProcessId(h, &mut pid);
            let n = GetClassNameW(h, name.as_mut_ptr(), 32) as usize;
            if pid == want.0 && want.2(h) && String::from_utf16_lossy(&name[..n]) == "HyperFluidDisplay" {
                want.1 = h;
                return 0;
            }
            1
        }
    }
    let mut want = (pid, null_mut::<c_void>(), fits);
    unsafe { EnumWindows(see, &mut want as *mut _ as isize) };
    (!want.1.is_null()).then_some(want.1)
}

/// Turn the phone off (a plain WM_CLOSE may only pause it).
pub fn close_window(h: Handle) {
    unsafe { PostMessageW(h, 0x10, 1, 0) };
}

/// Have a paused phone back; it may come to the front.
pub fn wake_window(h: Handle, pid: u32) {
    unsafe {
        AllowSetForegroundWindow(pid);
        PostMessageW(h, 0x8003, 0, 0);
    }
}

pub fn show_window(h: Handle) {
    unsafe {
        ShowWindow(h, 9); // SW_RESTORE
        SetForegroundWindow(h);
    }
}
