//! The window around Android's screen: a title, a bar of buttons, a menu
//! and the editor for [`crate::keymap`]. All of it belongs to the thread
//! that draws; the screen itself is a child window (see [`crate::hostgl`]).

use crate::input::{self, Host};
use crate::keymap::{Control, Map};
use crate::paint::{Area, Canvas, Icon, Ink};
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

type Handle = *mut c_void;

/// A phone with a real Linux kernel: it has a motion sensor, takes files
/// and can start again in the other mode.
pub static LIGHT: AtomicBool = AtomicBool::new(false);
/// Start it again once it is off.
pub static AGAIN: AtomicBool = AtomicBool::new(false);
/// How many pictures the window has shown, for the frame counter.
pub static PICTURES_SHOWN: AtomicU32 = AtomicU32::new(0);
/// Closing the window really ends the phone, rather than keeping it ready.
pub static QUIT: AtomicBool = AtomicBool::new(false);
/// The manager wants the kept phone's window back.
pub static WAKE: AtomicBool = AtomicBool::new(false);
/// The phone is kept: its window is hidden, and it stands still.
pub static KEPT: AtomicBool = AtomicBool::new(false);
/// Where the key mapping is kept.
pub static MAP_FILE: OnceLock<PathBuf> = OnceLock::new();
static TOP: AtomicUsize = AtomicUsize::new(0);
static SAID: Mutex<Option<(String, Instant)>> = Mutex::new(None);
static SHOT: AtomicBool = AtomicBool::new(false);

/// Tell the user something, in the title (from any thread).
pub fn say(text: impl Into<String>) {
    *SAID.lock().unwrap() = Some((text.into(), Instant::now()));
    let h = TOP.load(Relaxed) as Handle;
    if !h.is_null() {
        unsafe { PostMessageW(h, REPAINT, 0, 0) };
    }
}

/// Turn the phone off, from any thread; `again`: and start it in the other
/// mode. False if there is no window.
pub fn end(again: bool) -> bool {
    let h = TOP.load(Relaxed) as Handle;
    if h.is_null() {
        return false;
    }
    AGAIN.store(again, Relaxed);
    QUIT.store(true, Relaxed);
    if again {
        say("Restarting");
    }
    unsafe { PostMessageW(h, 0x10, 0, 0) != 0 } // WM_CLOSE
}

/// Take the window off the screen, from any thread. The manager sees by a
/// mark on it that the phone is kept, and sends it [`BACK`] to have it again.
pub fn hide() {
    let h = TOP.load(Relaxed) as Handle;
    unsafe { PostMessageW(h, HIDE, 0, 0) };
}

/// Where to save a picture of the screen, if one was asked for.
pub fn shot() -> Option<PathBuf> {
    if !SHOT.swap(false, Relaxed) {
        return None;
    }
    let dir = folder(&PICTURES)?.join("HyperFluid");
    let _ = std::fs::create_dir_all(&dir);
    (1..10000).map(|n| dir.join(format!("Screenshot {n}.png"))).find(|p| !p.exists())
}

// ---- Sizes and places ----

const TITLE: f32 = 46.0;
const PAD: f32 = 8.0;
/// The strip at the right: tools, and at its bottom Android's own buttons.
const BAR: f32 = 38.0;
/// The dark rim around the screen.
const RIM: f32 = 6.0;
pub const RIM_COLOR: u32 = 0x121013;
/// What the frame adds to the screen's size.
pub const EXTRA: (i32, i32) = ((PAD + RIM + RIM + PAD + BAR + PAD) as i32, (TITLE + RIM + RIM + PAD) as i32);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Btn {
    Back,
    Home,
    Recent,
    Send,
    Shake,
    Turn,
    Keys,
    Mouse,
    Mode,
    Menu,
    Minimize,
    Maximize,
    Close,
}

impl Btn {
    fn icon(self, zoomed: bool) -> Icon {
        match self {
            Btn::Back => Icon::Back,
            Btn::Home => Icon::Home,
            Btn::Recent => Icon::Recent,
            Btn::Send => Icon::Send,
            Btn::Shake => Icon::Shake,
            Btn::Turn => Icon::Turn,
            Btn::Keys => Icon::Keys,
            Btn::Mouse => Icon::Mouse,
            Btn::Mode if input::desktop() => Icon::Phone,
            Btn::Mode => Icon::Desktop,
            Btn::Menu => Icon::More,
            Btn::Minimize => Icon::Minimize,
            Btn::Maximize if zoomed => Icon::Restore,
            Btn::Maximize => Icon::Maximize,
            Btn::Close => Icon::Close,
        }
    }

    fn tip(self) -> &'static str {
        match self {
            Btn::Back => "Back",
            Btn::Home => "Home",
            Btn::Recent => "Recent apps",
            Btn::Send => "Install an app or send files",
            Btn::Shake => "Shake",
            Btn::Turn => "Rotate",
            Btn::Keys => "Keys as touch: on or off",
            Btn::Mouse => "Mouse and keyboard for games",
            Btn::Mode if input::desktop() => "Phone mode",
            Btn::Mode => "Desktop mode",
            Btn::Menu => "More",
            _ => "",
        }
    }

    fn key(self) -> Option<u16> {
        Some(match self {
            Btn::Back => input::KEY_BACK,
            Btn::Home => input::KEY_HOMEPAGE,
            Btn::Recent => input::KEY_APPSELECT,
            _ => return None,
        })
    }
}

/// The bar's buttons, in groups.
fn groups(light: bool, desktop: bool) -> [Vec<Btn>; 2] {
    let mut tools = Vec::new();
    if light {
        tools.push(Btn::Send);
        tools.push(Btn::Shake);
    }
    if light && !desktop {
        tools.push(Btn::Turn);
    }
    if !desktop {
        tools.push(Btn::Keys);
    }
    if light {
        tools.push(Btn::Mouse);
        tools.push(Btn::Mode);
    }
    tools.push(Btn::Menu);
    [tools, vec![Btn::Back, Btn::Home, Btn::Recent]]
}

struct Layout {
    /// Android's screen.
    screen: Area,
    bar: Area,
    buttons: Vec<(Btn, Area)>,
}

fn layout(w: f32, h: f32, shape: (u32, u32), light: bool, desktop: bool) -> Layout {
    let room = ((w - EXTRA.0 as f32).max(1.0), (h - EXTRA.1 as f32).max(1.0));
    let [x, y, sw, sh] = crate::device::fit(shape.0, shape.1, (room.0 as i32, room.1 as i32));
    let screen = Area::new(PAD + RIM + x as f32, TITLE + RIM + y as f32, sw as f32, sh as f32);
    let bar = Area::new(w - PAD - BAR, TITLE, BAR, h - TITLE - PAD);
    let mut buttons = Vec::new();
    let groups = groups(light, desktop);
    let n = groups.iter().map(Vec::len).sum::<usize>() as f32;
    let step = ((bar.h - 12.0) / n).min(36.0);
    let size = (step - 4.0).clamp(18.0, 32.0);
    let mut at = bar.y + 4.0;
    for (i, g) in groups.iter().enumerate() {
        if i == 1 {
            // (These are at the bottom, where Android has them.)
            at = bar.y + bar.h - 4.0 - step * g.len() as f32;
        }
        for b in g {
            buttons.push((*b, Area::new(bar.x + (BAR - size) / 2.0, at + (step - size) / 2.0, size, size)));
            at += step;
        }
    }
    for (i, b) in [Btn::Close, Btn::Maximize, Btn::Minimize].into_iter().enumerate() {
        buttons.push((b, Area::new(w - PAD - 36.0 * (i + 1) as f32, 6.0, 34.0, 34.0)));
    }
    Layout { screen, bar, buttons }
}

/// The display's size as it is turned now.
fn shape() -> (u32, u32) {
    let d = crate::device::current();
    if input::turned() % 2 == 1 { (d.height, d.width) } else { (d.width, d.height) }
}

// ---- The menu ----

#[derive(Clone, Copy, Debug, PartialEq)]
enum Item {
    Send,
    Received,
    Shot,
    Edit,
    Pin,
    Fps,
    Mode,
    Off,
    Line,
}

fn items() -> Vec<Item> {
    let mut v = Vec::new();
    if LIGHT.load(Relaxed) {
        v.extend([Item::Send, Item::Received, Item::Shot, Item::Line]);
    }
    if !input::desktop() {
        v.push(Item::Edit);
    }
    v.extend([Item::Pin, Item::Fps, Item::Line]);
    if LIGHT.load(Relaxed) {
        v.push(Item::Mode);
    }
    v.push(Item::Off);
    v
}

const MENU: f32 = 252.0;
const ROW: f32 = 36.0;
const THIN: f32 = 9.0;

fn rows() -> Vec<(Item, Area)> {
    let mut at = 6.0;
    items().into_iter().map(|i| {
        let h = if i == Item::Line { THIN } else { ROW };
        let a = Area::new(6.0, at, MENU - 12.0, h);
        at += h;
        (i, a)
    }).collect()
}

fn entry(i: Item, sure: Option<Item>) -> (Icon, &'static str) {
    if sure == Some(i) {
        return (Icon::Power, if i == Item::Mode { "Restart the phone now?" } else { "Turn it off now?" });
    }
    match i {
        Item::Send => (Icon::Send, "Send files to the phone..."),
        Item::Received => (Icon::Folder, "Files from the phone"),
        Item::Shot => (Icon::Camera, "Take a screenshot"),
        Item::Edit => (Icon::Keys, "Edit keys as touch..."),
        Item::Pin => (Icon::Pin, "Keep on top"),
        Item::Fps => (Icon::Desktop, "Show the frame rate"),
        Item::Mode if input::desktop() => (Icon::Phone, "Phone mode (restarts)"),
        Item::Mode => (Icon::Desktop, "Desktop mode (restarts)"),
        Item::Off | Item::Line => (Icon::Power, "Turn off"),
    }
}

// ---- State ----

#[derive(Clone, Copy)]
struct Now {
    top: Handle,
    screen: Handle,
    /// The menu, or a button's name; and the key editor.
    menu: Handle,
    tip: Handle,
    editor: Handle,
    hot: Option<Btn>,
    down: Option<Btn>,
    row: Option<Item>,
    /// Clicked once; a second click does it.
    sure: Option<Item>,
    glass: bool,
    pinned: bool,
    active: bool,
    /// The size before the screen was turned.
    before: (i32, i32),
    /// Which control the editor has hold of; whether it is dragged; and the
    /// stick's key to set next.
    chosen: Option<usize>,
    drag: bool,
    next: usize,
}

thread_local! {
    static NOW: Cell<Now> = const { Cell::new(Now {
        top: std::ptr::null_mut(), screen: std::ptr::null_mut(), menu: std::ptr::null_mut(), tip: std::ptr::null_mut(), editor: std::ptr::null_mut(),
        hot: None, down: None, row: None, sure: None, glass: false, pinned: false, active: true, before: (0, 0), chosen: None, drag: false, next: 0,
    }) };
    static KEYS: RefCell<Map> = RefCell::default();
    /// The frame counter, if it is on: the last second's, and what it goes by.
    static FPS: Cell<Option<(u32, u32, Instant)>> = const { Cell::new(None) };
    /// The app has the mouse; the parts of steps still to go.
    static GAME: Cell<Option<(f32, f32)>> = const { Cell::new(None) };
    static NAME: RefCell<String> = const { RefCell::new(String::new()) };
}

fn set(f: impl FnOnce(&mut Now)) {
    let mut n = NOW.get();
    f(&mut n);
    NOW.set(n);
}

fn give(events: Vec<Host>) {
    events.into_iter().for_each(input::post);
}

// ---- Windows ----

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct Rect {
    pub l: i32,
    pub t: i32,
    pub r: i32,
    pub b: i32,
}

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
struct Paint {
    dc: Handle,
    erase: i32,
    rect: Rect,
    rest: [u8; 40],
}

#[repr(C)]
struct Track {
    size: u32,
    flags: u32,
    hwnd: Handle,
    hover: u32,
}

#[repr(C)]
struct Bitmap {
    size: u32,
    w: i32,
    h: i32,
    planes: u16,
    bits: u16,
    rest: [u32; 6],
}

#[repr(C)]
struct Monitor {
    size: u32,
    all: Rect,
    work: Rect,
    flags: u32,
}

#[repr(C)]
struct OpenName {
    size: u32,
    owner: Handle,
    instance: Handle,
    filter: *const u16,
    custom: *mut u16,
    max_custom: u32,
    filter_index: u32,
    file: *mut u16,
    max_file: u32,
    title_out: *mut u16,
    max_title: u32,
    dir: *const u16,
    title: *const u16,
    flags: u32,
    offset: u16,
    extension: u16,
    default: *const u16,
    data: isize,
    hook: Handle,
    template: *const u16,
    reserved: Handle,
    reserved2: u32,
    flags2: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> Handle;
}
#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassW(c: *const WndClass) -> u16;
    fn CreateWindowExW(ex: u32, cls: *const u16, title: *const u16, style: u32, x: i32, y: i32, w: i32, h: i32, parent: Handle, menu: Handle, inst: Handle, param: *mut c_void) -> Handle;
    fn DestroyWindow(h: Handle) -> i32;
    fn DefWindowProcW(h: Handle, m: u32, w: usize, l: isize) -> isize;
    fn PostMessageW(h: Handle, m: u32, w: usize, l: isize) -> i32;
    fn SetPropW(h: Handle, name: *const u16, v: Handle) -> i32;
    fn RemovePropW(h: Handle, name: *const u16) -> Handle;
    fn SetForegroundWindow(h: Handle) -> i32;
    fn GetClientRect(h: Handle, r: *mut Rect) -> i32;
    fn GetWindowRect(h: Handle, r: *mut Rect) -> i32;
    fn SetWindowPos(h: Handle, after: Handle, x: i32, y: i32, w: i32, hh: i32, flags: u32) -> i32;
    fn ShowWindow(h: Handle, cmd: i32) -> i32;
    fn IsZoomed(h: Handle) -> i32;
    fn IsWindowVisible(h: Handle) -> i32;
    fn InvalidateRect(h: Handle, r: *const Rect, erase: i32) -> i32;
    fn BeginPaint(h: Handle, p: *mut Paint) -> Handle;
    fn EndPaint(h: Handle, p: *const Paint) -> i32;
    fn SetCapture(h: Handle) -> Handle;
    fn ReleaseCapture() -> i32;
    fn TrackMouseEvent(t: *mut Track) -> i32;
    fn ScreenToClient(h: Handle, p: *mut [i32; 2]) -> i32;
    fn ClientToScreen(h: Handle, p: *mut [i32; 2]) -> i32;
    fn SetTimer(h: Handle, id: usize, ms: u32, f: Handle) -> usize;
    fn KillTimer(h: Handle, id: usize) -> i32;
    fn GetSystemMetrics(index: i32) -> i32;
    fn LoadCursorW(inst: Handle, name: usize) -> Handle;
    fn SetCursor(c: Handle) -> Handle;
    fn SetCursorPos(x: i32, y: i32) -> i32;
    fn ClipCursor(r: *const Rect) -> i32;
    fn MonitorFromWindow(h: Handle, flags: u32) -> Handle;
    fn GetMonitorInfoW(m: Handle, i: *mut Monitor) -> i32;
    fn UpdateLayeredWindow(h: Handle, dst: Handle, at: *const [i32; 2], size: *const [i32; 2], src: Handle, from: *const [i32; 2], key: u32, blend: *const [u8; 4], flags: u32) -> i32;
    fn GetDC(h: Handle) -> Handle;
    fn ReleaseDC(h: Handle, dc: Handle) -> i32;
    fn DrawTextW(dc: Handle, s: *const u16, n: i32, r: *mut Rect, flags: u32) -> i32;
}
#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(dc: Handle) -> Handle;
    fn DeleteDC(dc: Handle) -> i32;
    fn CreateDIBSection(dc: Handle, b: *const Bitmap, usage: u32, bits: *mut *mut u32, section: Handle, offset: u32) -> Handle;
    fn SelectObject(dc: Handle, o: Handle) -> Handle;
    fn DeleteObject(o: Handle) -> i32;
    fn BitBlt(dc: Handle, x: i32, y: i32, w: i32, h: i32, from: Handle, fx: i32, fy: i32, op: u32) -> i32;
    fn CreateFontW(h: i32, w: i32, esc: i32, orient: i32, weight: i32, italic: u32, under: u32, strike: u32, charset: u32, out: u32, clip: u32, quality: u32, pitch: u32, face: *const u16) -> Handle;
    fn SetBkMode(dc: Handle, mode: i32) -> i32;
    fn SetTextColor(dc: Handle, c: u32) -> u32;
    fn GdiFlush() -> i32;
}
#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmSetWindowAttribute(h: Handle, what: u32, v: *const i32, n: u32) -> i32;
    fn DwmExtendFrameIntoClientArea(h: Handle, margins: *const [i32; 4]) -> i32;
}
#[link(name = "shell32")]
unsafe extern "system" {
    fn DragAcceptFiles(h: Handle, on: i32);
    fn DragQueryFileW(d: Handle, i: u32, out: *mut u16, n: u32) -> u32;
    fn DragFinish(d: Handle);
    fn SHGetKnownFolderPath(id: *const [u8; 16], flags: u32, token: Handle, out: *mut *mut u16) -> i32;
    fn ShellExecuteW(h: Handle, verb: *const u16, file: *const u16, args: *const u16, dir: *const u16, show: i32) -> Handle;
}
#[link(name = "comdlg32")]
unsafe extern "system" {
    fn GetOpenFileNameW(o: *mut OpenName) -> i32;
}
#[link(name = "ole32")]
unsafe extern "system" {
    fn CoTaskMemFree(p: *mut u16);
}

const REPAINT: u32 = 0x8001;
/// (The manager's `win.rs` knows this number, and the mark's name.)
const BACK: u32 = 0x8003;
const HIDE: u32 = 0x8004;
const MARK: &str = "HyperFluidKept";
const TIP_TIMER: usize = 1;
const SAID_TIMER: usize = 2;
const FPS_TIMER: usize = 3;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// {374DE290-123F-4565-9164-39C4925E467B}, {33E28130-4E1E-4676-835A-98395C3BC3BB}
pub const DOWNLOADS: [u8; 16] = [0x90, 0xe2, 0x4d, 0x37, 0x3f, 0x12, 0x65, 0x45, 0x91, 0x64, 0x39, 0xc4, 0x92, 0x5e, 0x46, 0x7b];
const PICTURES: [u8; 16] = [0x30, 0x81, 0xe2, 0x33, 0x1e, 0x4e, 0x76, 0x46, 0x83, 0x5a, 0x98, 0x39, 0x5c, 0x3b, 0xc3, 0xbb];

/// One of the user's own folders.
pub fn folder(id: &[u8; 16]) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    unsafe {
        let mut p = std::ptr::null_mut();
        let ok = SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut p) == 0;
        let path = (ok && !p.is_null()).then(|| {
            let n = (0..).take_while(|&i| *p.add(i) != 0).count();
            PathBuf::from(std::ffi::OsString::from_wide(std::slice::from_raw_parts(p, n)))
        });
        CoTaskMemFree(p);
        path
    }
}

fn inner(h: Handle) -> (i32, i32) {
    let mut r = Rect::default();
    unsafe { GetClientRect(h, &mut r) };
    (r.r, r.b)
}

fn redraw(h: Handle) {
    if !h.is_null() {
        unsafe { InvalidateRect(h, std::ptr::null(), 0) };
    }
}

/// A picture that GDI can draw on and copy from.
struct Sheet {
    dc: Handle,
    bitmap: Handle,
    old: Handle,
    bits: *mut u32,
    len: usize,
}

impl Sheet {
    fn new(w: i32, h: i32) -> Option<Sheet> {
        let b = Bitmap { size: 40, w, h: -h, planes: 1, bits: 32, rest: [0; 6] };
        unsafe {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            let mut bits = std::ptr::null_mut();
            let bitmap = CreateDIBSection(dc, &b, 0, &mut bits, std::ptr::null_mut(), 0);
            if bitmap.is_null() {
                DeleteDC(dc);
                return None;
            }
            Some(Sheet { dc, bitmap, old: SelectObject(dc, bitmap), bits, len: (w * h) as usize })
        }
    }

    fn px(&mut self) -> &mut [u32] {
        // SAFETY: the bitmap's own memory, `len` pixels, until it is dropped.
        unsafe { std::slice::from_raw_parts_mut(self.bits, self.len) }
    }
}

impl Drop for Sheet {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Align {
    Left,
    Center,
}

/// Write a line of text, cut off with dots where it doesn't fit.
fn text(c: &mut Canvas, s: &str, a: Area, size: f32, bold: bool, ink: Ink, align: Align) {
    let (w, h) = (a.w as i32, a.h as i32);
    if w < 1 || h < 1 {
        return;
    }
    let Some(mut sheet) = Sheet::new(w, h) else { return };
    let s: Vec<u16> = s.encode_utf16().collect();
    let face = wide("Segoe UI Variable Text");
    unsafe {
        let font = CreateFontW(-(size as i32), 0, 0, 0, if bold { 600 } else { 400 }, 0, 0, 0, 1, 0, 0, 4, 0, face.as_ptr());
        let old = SelectObject(sheet.dc, font);
        SetBkMode(sheet.dc, 1);
        SetTextColor(sheet.dc, 0xffffff);
        let mut r = Rect { l: 0, t: 0, r: w, b: h };
        // DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS
        DrawTextW(sheet.dc, s.as_ptr(), s.len() as i32, &mut r, 0x20 | 0x04 | 0x800 | 0x8000 | (align == Align::Center) as u32);
        GdiFlush();
        SelectObject(sheet.dc, old);
        DeleteObject(font);
    }
    for (i, p) in sheet.px().iter().enumerate() {
        let part = (p >> 8 & 255) as f32 / 255.0;
        if part > 0.0 {
            c.dot(a.x as usize + i % w as usize, a.y as usize + i / w as usize, ink, part);
        }
    }
}

const WHITE: u32 = 0xffffff;
const ACCENT: u32 = 0x6f9bff;
const RED: u32 = 0xe5484d;

/// The ground of a window: tinted glass, or without it plain.
fn ground(w: i32, h: i32, glass: bool) -> Canvas {
    let mut c = Canvas::new(w.max(1) as usize, h.max(1) as usize);
    c.fill(Area::new(-2.0, -2.0, w as f32 + 4.0, h as f32 + 4.0), 0.0, Ink(0x211b20, if glass { 0.62 } else { 1.0 }));
    c
}

/// Paint a window with what `draw` makes.
fn paint(h: Handle, draw: impl FnOnce(i32, i32) -> Canvas) {
    let mut p = Paint { dc: std::ptr::null_mut(), erase: 0, rect: Rect::default(), rest: [0; 40] };
    unsafe { BeginPaint(h, &mut p) };
    let (w, hh) = inner(h);
    if w > 0 && hh > 0 {
        if let Some(mut s) = Sheet::new(w, hh) {
            s.px().copy_from_slice(&draw(w, hh).px);
            unsafe { BitBlt(p.dc, 0, 0, w, hh, s.dc, 0, 0, 0x00cc_0020) };
        }
    }
    unsafe { EndPaint(h, &p) };
}

fn places(h: Handle) -> Layout {
    let (w, hh) = inner(h);
    layout(w as f32, hh as f32, shape(), LIGHT.load(Relaxed), input::desktop())
}

fn draw_top(h: Handle, w: i32, hh: i32) -> Canvas {
    let n = NOW.get();
    let l = places(h);
    let mut c = ground(w, hh, n.glass);
    let bright = if n.active { 1.0 } else { 0.6 };
    // The title: a small phone, the name, and what goes on.
    c.icon(if input::desktop() { Icon::Desktop } else { Icon::Phone }, Area::new(PAD + 4.0, 11.0, 24.0, 24.0), 20.0, Ink(WHITE, 0.7 * bright));
    let said = SAID.lock().unwrap().clone().filter(|s| s.1.elapsed() < Duration::from_secs(5));
    let room = w as f32 - PAD - 36.0 * 3.0 - 52.0;
    let name = NAME.with_borrow(String::clone);
    text(&mut c, &name, Area::new(44.0, 6.0, room, 19.0), 14.0, true, Ink(WHITE, 0.92 * bright), Align::Left);
    let rate = FPS.get().map(|f| format!("{} FPS", f.0));
    let (line, ink) = match &said {
        Some(s) => (s.0.as_str(), Ink(ACCENT, 1.0)),
        None if rate.is_some() => (rate.as_deref().unwrap_or_default(), Ink(ACCENT, 1.0)),
        None if input::desktop() => ("Desktop mode", Ink(WHITE, 0.5 * bright)),
        None => ("Android phone", Ink(WHITE, 0.5 * bright)),
    };
    text(&mut c, line, Area::new(44.0, 24.0, room, 16.0), 12.0, false, ink, Align::Left);
    // The screen's rim.
    let rim = l.screen.grown(RIM);
    c.fill(rim, 20.0, Ink(RIM_COLOR, 1.0));
    c.outline(rim, 20.0, 1.0, Ink(WHITE, 0.16));
    // The bar.
    c.fill(l.bar, 14.0, Ink(WHITE, 0.055));
    c.outline(l.bar, 14.0, 1.0, Ink(WHITE, 0.1));
    let zoomed = unsafe { IsZoomed(h) } != 0;
    for (b, a) in &l.buttons {
        let (hot, down) = (n.hot == Some(*b), n.down == Some(*b));
        let on = match b {
            Btn::Keys => KEYS.with_borrow(|k| k.on),
            Btn::Mouse => GAME.get().is_some(),
            Btn::Turn => input::turned() != 0,
            Btn::Menu => !n.menu.is_null(),
            _ => false,
        };
        if on {
            c.fill(*a, 10.0, Ink(ACCENT, 0.28));
        }
        if hot || down {
            let ink = if *b == Btn::Close { Ink(RED, if down { 0.75 } else { 1.0 }) } else { Ink(WHITE, if down { 0.2 } else { 0.11 }) };
            c.fill(*a, 10.0, ink);
        }
        let small = matches!(b, Btn::Close | Btn::Maximize | Btn::Minimize);
        c.icon(b.icon(zoomed), *a, if small { 14.0 } else { (a.h * 0.58).min(19.0) }, if on { Ink(0xbcd0ff, 1.0) } else { Ink(WHITE, if hot { 1.0 } else { 0.82 * bright }) });
    }
    c
}

fn draw_menu(w: i32, h: i32) -> Canvas {
    let n = NOW.get();
    let mut c = ground(w, h, n.glass);
    for (i, a) in rows() {
        if i == Item::Line {
            c.line(&[(a.x + 8.0, a.y + THIN / 2.0), (a.x + a.w - 8.0, a.y + THIN / 2.0)], 1.0, Ink(WHITE, 0.14));
            continue;
        }
        if n.row == Some(i) {
            c.fill(a, 8.0, Ink(WHITE, 0.11));
        }
        let (icon, label) = entry(i, n.sure);
        let ink = if n.sure == Some(i) { Ink(0xff8a8d, 1.0) } else { Ink(WHITE, 0.92) };
        c.icon(icon, Area::new(a.x + 8.0, a.y, 24.0, a.h), 18.0, ink);
        text(&mut c, label, Area::new(a.x + 42.0, a.y, a.w - 70.0, a.h), 14.0, false, ink, Align::Left);
        if (i == Item::Pin && n.pinned) || (i == Item::Fps && FPS.get().is_some()) {
            c.icon(Icon::Check, Area::new(a.x + a.w - 28.0, a.y, 20.0, a.h), 16.0, Ink(ACCENT, 1.0));
        }
    }
    c
}

fn popup(at: (i32, i32), size: (i32, i32), proc_name: &str) -> Handle {
    let n = NOW.get();
    let cls = wide(proc_name);
    unsafe {
        // WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST; WS_POPUP
        let h = CreateWindowExW(0x0800_0088, cls.as_ptr(), [0].as_ptr(), 0x8000_0000, at.0, at.1, size.0, size.1, n.top, std::ptr::null_mut(), GetModuleHandleW(std::ptr::null()), std::ptr::null_mut());
        glass(h);
        ShowWindow(h, 4); // SW_SHOWNOACTIVATE
        h
    }
}

/// Dark, with round corners, and see-through where Windows can.
fn glass(h: Handle) -> bool {
    unsafe {
        DwmSetWindowAttribute(h, 20, &1, 4); // DWMWA_USE_IMMERSIVE_DARK_MODE
        DwmSetWindowAttribute(h, 33, &2, 4); // DWMWA_WINDOW_CORNER_PREFERENCE: round
        // DWMWA_SYSTEMBACKDROP_TYPE: acrylic (from Windows 11 22H2 on)
        let ok = std::env::var("HF_GLASS").map_or(true, |v| v != "0") && DwmSetWindowAttribute(h, 38, &3, 4) == 0;
        DwmExtendFrameIntoClientArea(h, &if ok { [-1; 4] } else { [0, 0, 0, 1] });
        ok
    }
}

fn close_tip() {
    let t = NOW.get().tip;
    set(|n| n.tip = std::ptr::null_mut());
    if !t.is_null() {
        unsafe { DestroyWindow(t) };
    }
}

fn close_menu() {
    let n = NOW.get();
    if !n.menu.is_null() {
        set(|n| (n.menu, n.row, n.sure) = (std::ptr::null_mut(), None, None));
        unsafe { DestroyWindow(n.menu) };
        redraw(n.top);
    }
}

fn open_menu() {
    let n = NOW.get();
    close_tip();
    let l = places(n.top);
    let Some((_, a)) = l.buttons.iter().find(|b| b.0 == Btn::Menu) else { return };
    let h = rows().last().map_or(0.0, |r| r.1.y + r.1.h) + 6.0;
    let mut p = [(a.x - MENU - 8.0) as i32, a.y.min(inner(n.top).1 as f32 - h - 8.0).max(8.0) as i32];
    unsafe { ClientToScreen(n.top, &mut p) };
    let m = popup((p[0], p[1]), (MENU as i32, h as i32), "HyperFluidMenu");
    set(|n| n.menu = m);
    redraw(n.top);
}

/// The windows: around, and Android's screen (whose messages go to `proc_`).
pub fn create(title: &str, screen: (u32, u32), proc_: unsafe extern "system" fn(Handle, u32, usize, isize) -> isize) -> (Handle, Handle) {
    let (w, h) = (screen.0 as i32 + EXTRA.0, screen.1 as i32 + EXTRA.1);
    unsafe {
        let inst = GetModuleHandleW(std::ptr::null());
        let arrow = LoadCursorW(std::ptr::null_mut(), 32512);
        let names = [("HyperFluidDisplay", top_proc as unsafe extern "system" fn(_, _, _, _) -> _), ("HyperFluidScreen", proc_), ("HyperFluidMenu", menu_proc), ("HyperFluidTip", tip_proc), ("HyperFluidKeys", editor_proc)];
        for (name, proc_) in names {
            let name = wide(name);
            RegisterClassW(&WndClass { style: 0x20, proc_, cls_extra: 0, wnd_extra: 0, instance: inst, icon: std::ptr::null_mut(), cursor: arrow, background: std::ptr::null_mut(), menu: std::ptr::null(), name: name.as_ptr() });
        }
        NAME.set(title.to_string());
        KEYS.set(MAP_FILE.get().and_then(|p| std::fs::read_to_string(p).ok()).map_or(Map::default(), |t| Map::from_text(&t)));
        // WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, without WS_SYSMENU: Windows
        // would draw its own buttons through the glass.
        let top = CreateWindowExW(0, wide("HyperFluidDisplay").as_ptr(), wide(title).as_ptr(), 0x02c7_0000, 100, 40, w, h, std::ptr::null_mut(), std::ptr::null_mut(), inst, std::ptr::null_mut());
        if top.is_null() {
            return (top, top);
        }
        // WS_CHILD | WS_VISIBLE
        let child = CreateWindowExW(0, wide("HyperFluidScreen").as_ptr(), [0].as_ptr(), 0x5000_0000, 0, 0, screen.0 as i32, screen.1 as i32, top, std::ptr::null_mut(), inst, std::ptr::null_mut());
        let see = glass(top);
        set(|n| (n.top, n.screen, n.glass) = (top, child, see));
        TOP.store(top as usize, Relaxed);
        // The frame is ours to draw now: SWP_FRAMECHANGED (no move, size, order).
        SetWindowPos(top, std::ptr::null_mut(), 0, 0, w, h, 0x26);
        arrange();
        if LIGHT.load(Relaxed) {
            DragAcceptFiles(top, 1);
        }
        if std::env::var("HF_SHOW_FPS").is_ok_and(|v| v == "1") {
            count(true);
        }
        (top, child)
    }
}

pub fn show() {
    unsafe { ShowWindow(NOW.get().top, 5) };
}

/// Put the screen where it belongs.
fn arrange() {
    let n = NOW.get();
    if n.screen.is_null() {
        return;
    }
    let s = places(n.top).screen;
    unsafe {
        SetWindowPos(n.screen, std::ptr::null_mut(), s.x as i32, s.y as i32, s.w as i32, s.h as i32, 0x14);
        if n.glass {
            // The glass is around the screen, not under it: that would shine through.
            let (w, h) = inner(n.top);
            DwmExtendFrameIntoClientArea(n.top, &[s.x as i32, w - (s.x + s.w) as i32, s.y as i32, h - (s.y + s.h) as i32]);
        }
    }
    if !n.editor.is_null() {
        draw_editor();
    }
    redraw(n.top);
}

/// Turn the phone on its side, or back.
fn turn() {
    let n = NOW.get();
    close_menu();
    input::turn();
    KEYS.with_borrow_mut(Map::let_go);
    if unsafe { IsZoomed(n.top) } != 0 {
        arrange();
        return;
    }
    let mut r = Rect::default();
    let mut m = Monitor { size: 40, all: r, work: r, flags: 0 };
    unsafe {
        GetWindowRect(n.top, &mut r);
        GetMonitorInfoW(MonitorFromWindow(n.top, 2), &mut m);
    }
    let (w, h) = (r.r - r.l, r.b - r.t);
    let most = (m.work.r - m.work.l, m.work.b - m.work.t);
    let d = shape();
    // As large as before; on its side it may be wider than it was high.
    let to = if n.before != (0, 0) && input::turned() == 0 {
        n.before
    } else {
        let wide = (((h - EXTRA.1) as f32 * 1.4) as i32).min(most.0 * 9 / 10 - EXTRA.0);
        let high = (wide as i64 * d.1 as i64 / d.0 as i64) as i32;
        let high = high.min(most.1 - EXTRA.1);
        ((high as i64 * d.0 as i64 / d.1 as i64) as i32 + EXTRA.0, high + EXTRA.1)
    };
    set(|n| n.before = (w, h));
    // The middle stays, as far as the desktop goes.
    let x = ((r.l + r.r - to.0) / 2).clamp(m.work.l, (m.work.r - to.0).max(m.work.l));
    let y = ((r.t + r.b - to.1) / 2).clamp(m.work.t, (m.work.b - to.1).max(m.work.t));
    unsafe { SetWindowPos(n.top, std::ptr::null_mut(), x, y, to.0, to.1, 0x14) };
    arrange();
}

/// Ask for files, and send them.
fn pick() {
    let owner = NOW.get().top as usize;
    // (On a thread of its own: this one draws.)
    std::thread::spawn(move || {
        let mut out = vec![0u16; 1 << 16];
        let (filter, title) = (wide("All files\0*.*\0"), wide("Send to the phone"));
        // SAFETY: plain values, for which zeros are right.
        let mut o: OpenName = unsafe { std::mem::zeroed() };
        (o.size, o.owner) = (size_of::<OpenName>() as u32, owner as Handle);
        (o.filter, o.title) = (filter.as_ptr(), title.as_ptr());
        (o.file, o.max_file) = (out.as_mut_ptr(), out.len() as u32);
        // Several, explorer's look, must exist, hide read-only, no new current folder.
        o.flags = 0x200 | 0x8_0000 | 0x1000 | 0x4 | 0x8;
        if unsafe { GetOpenFileNameW(&mut o) } == 0 {
            return;
        }
        let parts: Vec<PathBuf> = out.split(|c| *c == 0).take_while(|p| !p.is_empty()).map(path_of).collect();
        let files = if parts.len() < 2 { parts } else { parts[1..].iter().map(|f| parts[0].join(f)).collect() };
        crate::linuxvm::share::send(files);
    });
}

fn path_of(p: &[u16]) -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    std::ffi::OsString::from_wide(p).into()
}

fn dropped(d: Handle) {
    let mut files = Vec::new();
    unsafe {
        for i in 0..DragQueryFileW(d, u32::MAX, std::ptr::null_mut(), 0) {
            let mut b = vec![0u16; DragQueryFileW(d, i, std::ptr::null_mut(), 0) as usize + 1];
            let n = DragQueryFileW(d, i, b.as_mut_ptr(), b.len() as u32) as usize;
            files.push(path_of(&b[..n]));
        }
        DragFinish(d);
    }
    crate::linuxvm::share::send(files);
}

/// Count the pictures shown, or no more.
fn count(on: bool) {
    let n = NOW.get();
    FPS.set(on.then(|| (0, PICTURES_SHOWN.load(Relaxed), Instant::now())));
    unsafe {
        if on {
            SetTimer(n.top, FPS_TIMER, 1000, std::ptr::null_mut());
        } else {
            KillTimer(n.top, FPS_TIMER);
        }
    }
    redraw(n.top);
}

fn press(b: Btn) {
    let n = NOW.get();
    match b {
        Btn::Send => pick(),
        Btn::Shake => {
            input::shake();
            say("Shaking");
        }
        Btn::Turn => turn(),
        Btn::Keys => {
            let empty = KEYS.with_borrow(|k| k.all.is_empty());
            if empty {
                open_editor();
            } else {
                stop_looking();
                KEYS.with_borrow_mut(|k| k.on = !k.on);
                save_keys();
                say(if KEYS.with_borrow(|k| k.on) { "Keys as touch: on" } else { "Keys as touch: off" });
            }
        }
        Btn::Mouse => play(true),
        // The menu asks whether to restart.
        Btn::Mode => {
            open_menu();
            choose(Item::Mode);
        }
        Btn::Menu => open_menu(),
        Btn::Minimize => _ = unsafe { ShowWindow(n.top, 6) },
        Btn::Maximize => _ = unsafe { ShowWindow(n.top, if IsZoomed(n.top) != 0 { 9 } else { 3 }) },
        Btn::Close => input::post(Host::Close),
        Btn::Back | Btn::Home | Btn::Recent => {}
    }
    redraw(n.top);
}

fn choose(i: Item) {
    let n = NOW.get();
    if matches!(i, Item::Mode | Item::Off) && n.sure != Some(i) {
        set(|n| n.sure = Some(i));
        redraw(n.menu);
        return;
    }
    close_menu();
    match i {
        Item::Send => pick(),
        Item::Received => {
            if let Some(d) = folder(&DOWNLOADS).map(|d| d.join("HyperFluid")) {
                let _ = std::fs::create_dir_all(&d);
                let d = wide(&d.to_string_lossy());
                unsafe { ShellExecuteW(n.top, wide("open").as_ptr(), d.as_ptr(), std::ptr::null(), std::ptr::null(), 5) };
            }
        }
        Item::Shot => SHOT.store(true, Relaxed),
        Item::Edit => open_editor(),
        Item::Pin => {
            set(|n| n.pinned = !n.pinned);
            // HWND_TOPMOST or HWND_NOTOPMOST; no move, size or activation
            unsafe { SetWindowPos(n.top, if n.pinned { -2isize } else { -1 } as Handle, 0, 0, 0, 0, 0x13) };
        }
        Item::Fps => count(FPS.get().is_none()),
        Item::Mode => {
            AGAIN.store(true, Relaxed);
            QUIT.store(true, Relaxed);
            say("Restarting");
            input::post(Host::Close);
        }
        Item::Off => {
            QUIT.store(true, Relaxed);
            input::post(Host::Close);
        }
        Item::Line => {}
    }
}

/// A point in the window as Windows gives it.
fn point(l: isize) -> (f32, f32) {
    (l as i16 as f32, (l >> 16) as i16 as f32)
}

unsafe extern "system" fn top_proc(h: Handle, m: u32, w: usize, l: isize) -> isize {
    let n = NOW.get();
    let hit = |p: (f32, f32)| places(h).buttons.iter().find(|b| b.1.has(p.0, p.1)).map(|b| b.0);
    match m {
        // WM_NCCALCSIZE: all of it is ours, except what hangs over the
        // desktop's edges when maximized.
        0x83 if w != 0 => {
            if unsafe { IsZoomed(h) } != 0 {
                let r = unsafe { &mut *(l as *mut Rect) };
                let edge = unsafe { GetSystemMetrics(32) + GetSystemMetrics(92) };
                (r.l, r.t, r.r, r.b) = (r.l + edge, r.t + edge, r.r - edge, r.b - edge);
            }
        }
        0x84 => {
            // WM_NCHITTEST
            let mut p = [l as i16 as i32, (l >> 16) as i16 as i32];
            unsafe { ScreenToClient(h, &mut p) };
            let (cw, ch) = inner(h);
            if unsafe { IsZoomed(h) } == 0 {
                let (left, right, up, low) = (p[0] < 6, p[0] >= cw - 6, p[1] < 5, p[1] >= ch - 6);
                let edge = match (left, right, up, low) {
                    (true, _, true, _) => 13,
                    (_, true, true, _) => 14,
                    (true, _, _, true) => 16,
                    (_, true, _, true) => 17,
                    (true, ..) => 10,
                    (_, true, ..) => 11,
                    (_, _, true, _) => 12,
                    (_, _, _, true) => 15,
                    _ => 0,
                };
                if edge != 0 {
                    return edge;
                }
            }
            let title = p[1] < TITLE as i32 && hit((p[0] as f32, p[1] as f32)).is_none();
            return if title { 2 } else { 1 }; // HTCAPTION, HTCLIENT
        }
        0x214 => {
            // WM_SIZING
            sizing(w, unsafe { &mut *(l as *mut Rect) });
            return 1;
        }
        0x05 => {
            // WM_SIZE
            close_menu();
            if w != 1 && !n.top.is_null() {
                arrange();
            }
        }
        0x03 => {
            // WM_MOVE
            close_menu();
            if !n.editor.is_null() {
                draw_editor();
            }
        }
        0x06 => {
            // WM_ACTIVATE
            set(|n| n.active = w & 0xffff != 0);
            redraw(h);
            return unsafe { DefWindowProcW(h, m, w, l) };
        }
        0x14 => return 1, // WM_ERASEBKGND
        0x0f => paint(h, |w, hh| draw_top(h, w, hh)),
        0x200 => {
            let hot = hit(point(l));
            if hot != n.hot {
                set(|n| n.hot = hot);
                close_tip();
                redraw(h);
                unsafe {
                    TrackMouseEvent(&mut Track { size: size_of::<Track>() as u32, flags: 2, hwnd: h, hover: 0 });
                    if hot.is_some_and(|b| !b.tip().is_empty()) && NOW.get().menu.is_null() {
                        SetTimer(h, TIP_TIMER, 450, std::ptr::null_mut());
                    } else {
                        KillTimer(h, TIP_TIMER);
                    }
                }
            }
        }
        0x2a3 => {
            // WM_MOUSELEAVE
            set(|n| n.hot = None);
            unsafe { KillTimer(h, TIP_TIMER) };
            close_tip();
            redraw(h);
        }
        0x201 | 0x203 => {
            // WM_LBUTTONDOWN
            let b = hit(point(l));
            close_tip();
            let was = !n.menu.is_null();
            close_menu();
            // (On its button the open menu just closes.)
            let b = b.filter(|b| !(was && *b == Btn::Menu));
            set(|n| n.down = b);
            if let Some(b) = b {
                unsafe { SetCapture(h) };
                if let Some(k) = b.key() {
                    input::post(Host::Key(k, true));
                }
            }
            redraw(h);
        }
        0x202 | 0x215 => {
            // WM_LBUTTONUP, WM_CAPTURECHANGED
            if let Some(b) = n.down {
                set(|n| n.down = None);
                unsafe { ReleaseCapture() };
                if let Some(k) = b.key() {
                    input::post(Host::Key(k, false));
                } else if m == 0x202 && hit(point(l)) == Some(b) {
                    press(b);
                }
                redraw(h);
            }
        }
        0x113 if w == FPS_TIMER => {
            if let Some((_, from, t)) = FPS.get() {
                let now = PICTURES_SHOWN.load(Relaxed);
                let rate = (now.wrapping_sub(from) as f32 / t.elapsed().as_secs_f32().max(0.1)).round() as u32;
                FPS.set(Some((rate, now, Instant::now())));
                unsafe { InvalidateRect(h, &Rect { l: 0, t: 0, r: inner(h).0, b: TITLE as i32 }, 0) };
            }
        }
        0x113 => {
            // WM_TIMER
            unsafe { KillTimer(h, w) };
            if w == TIP_TIMER {
                open_tip();
            } else {
                redraw(h);
            }
        }
        REPAINT => {
            unsafe { SetTimer(h, SAID_TIMER, 5100, std::ptr::null_mut()) };
            redraw(h);
        }
        HIDE => unsafe {
            SetPropW(h, wide(MARK).as_ptr(), 1 as Handle);
            ShowWindow(h, 0);
        },
        BACK => unsafe {
            if !RemovePropW(h, wide(MARK).as_ptr()).is_null() {
                WAKE.store(true, Relaxed);
                if std::env::var("HF_DISPLAY").map_or(true, |v| v != "0") {
                    ShowWindow(h, 5);
                    SetForegroundWindow(h);
                }
            }
        },
        0x233 => dropped(w as Handle), // WM_DROPFILES
        0x08 => {
            // WM_KILLFOCUS
            close_menu();
            play(false);
            stop_looking();
            KEYS.with_borrow_mut(Map::let_go);
            return unsafe { crate::hostgl::screen_message(n.screen, m, w, l) };
        }
        // The keys, the wheel, scripts and the end are the screen's.
        0x10 | 0x100 | 0x101 | 0x104 | 0x105 | 0x20a | 0x20e | 0x8000 if !n.screen.is_null() => {
            // (WM_CLOSE with a 1: the manager's Stop.)
            if m == 0x10 && w == 1 {
                QUIT.store(true, Relaxed);
            }
            // (Alt+F4 is Windows'.)
            if m == 0x104 && w == 0x73 {
                return unsafe { DefWindowProcW(h, m, w, l) };
            }
            return unsafe { crate::hostgl::screen_message(n.screen, m, w, l) };
        }
        _ => return unsafe { DefWindowProcW(h, m, w, l) },
    }
    0
}

/// The window keeps the screen's shape. `edge` is dragged.
fn sizing(edge: usize, r: &mut Rect) {
    let tallest = unsafe { GetSystemMetrics(79) }; // SM_CYVIRTUALSCREEN
    let (w, h) = crate::device::shaped(shape(), r.r - r.l, r.b - r.t, EXTRA, matches!(edge, 3 | 6), tallest);
    // The opposite edges stay.
    if matches!(edge, 1 | 4 | 7) {
        r.l = r.r - w;
    } else {
        r.r = r.l + w;
    }
    if matches!(edge, 3..=5) {
        r.t = r.b - h;
    } else {
        r.b = r.t + h;
    }
}

fn open_tip() {
    let n = NOW.get();
    let Some(b) = n.hot.filter(|_| n.menu.is_null()) else { return };
    let Some((_, a)) = places(n.top).buttons.into_iter().find(|x| x.0 == b) else { return };
    let w = 22 + b.tip().len() as i32 * 7;
    let mut p = [a.x as i32 - w - 8, (a.y + a.h / 2.0) as i32 - 14];
    unsafe { ClientToScreen(n.top, &mut p) };
    let t = popup((p[0], p[1]), (w, 28), "HyperFluidTip");
    set(|n| n.tip = t);
}

unsafe extern "system" fn tip_proc(h: Handle, m: u32, w: usize, l: isize) -> isize {
    match m {
        0x14 => 1,
        0x0f => {
            let n = NOW.get();
            paint(h, |w, hh| {
                let mut c = ground(w, hh, n.glass);
                text(&mut c, n.hot.map_or("", Btn::tip), Area::new(4.0, 0.0, w as f32 - 8.0, hh as f32), 12.0, false, Ink(WHITE, 0.92), Align::Center);
                c
            });
            0
        }
        0x84 => -1, // the mouse goes through it
        _ => unsafe { DefWindowProcW(h, m, w, l) },
    }
}

unsafe extern "system" fn menu_proc(h: Handle, m: u32, w: usize, l: isize) -> isize {
    let hit = |p: (f32, f32)| rows().into_iter().find(|r| r.0 != Item::Line && r.1.has(p.0, p.1)).map(|r| r.0);
    match m {
        0x14 => return 1,
        0x0f => paint(h, draw_menu),
        0x200 => {
            let row = hit(point(l));
            if row != NOW.get().row {
                set(|n| n.row = row);
                redraw(h);
                unsafe { TrackMouseEvent(&mut Track { size: size_of::<Track>() as u32, flags: 2, hwnd: h, hover: 0 }) };
            }
        }
        0x2a3 => {
            set(|n| n.row = None);
            redraw(h);
        }
        0x202 => {
            if let Some(i) = hit(point(l)) {
                choose(i);
            }
        }
        0x21 => return 3, // WM_MOUSEACTIVATE: MA_NOACTIVATE
        _ => return unsafe { DefWindowProcW(h, m, w, l) },
    }
    0
}

// ---- Keys as touch ----

fn save_keys() {
    if let Some(p) = MAP_FILE.get() {
        if KEYS.with_borrow(|k| std::fs::write(p, k.to_text())).is_err() {
            say("The keys could not be saved");
        }
    }
}

fn aspect() -> f32 {
    let (w, h) = inner(NOW.get().screen);
    w.max(1) as f32 / h.max(1) as f32
}

/// The middle of the screen, on the desktop.
fn middle() -> [i32; 2] {
    let n = NOW.get();
    let (w, h) = inner(n.screen);
    let mut p = [w / 2, h / 2];
    unsafe { ClientToScreen(n.screen, &mut p) };
    p
}

/// The mouse looks around, or no more.
fn follow_look(was: bool) {
    let is = KEYS.with_borrow(Map::looking);
    if is == was {
        return;
    }
    hold_mouse(is);
    say(if is { "The mouse looks around" } else { "The mouse is free" });
}

/// Keep the cursor over the screen, out of sight; or let it go.
fn hold_mouse(hold: bool) {
    unsafe {
        // (Not the user's cursor, for a window that isn't there.)
        if IsWindowVisible(NOW.get().top) == 0 {
            return;
        }
        if hold {
            let n = NOW.get();
            let (w, h) = inner(n.screen);
            let mut p = [0, 0];
            ClientToScreen(n.screen, &mut p);
            ClipCursor(&Rect { l: p[0], t: p[1], r: p[0] + w, b: p[1] + h });
            let m = middle();
            SetCursorPos(m[0], m[1]);
            SetCursor(std::ptr::null_mut());
        } else {
            ClipCursor(std::ptr::null());
            SetCursor(LoadCursorW(std::ptr::null_mut(), 32512));
        }
    }
}

/// The app has the PC's mouse and keyboard themselves, or no more: every
/// motion, however far, and Escape as Escape. (It is
/// for apps that take the mouse over: Android draws no pointer here.)
fn play(on: bool) {
    if on == GAME.get().is_some() || (on && !NOW.get().editor.is_null()) {
        return;
    }
    stop_looking();
    KEYS.with_borrow_mut(Map::let_go);
    input::post(Host::Release);
    GAME.set(on.then_some((0.0, 0.0)));
    hold_mouse(on);
    say(if on { "Right Ctrl gives the mouse back" } else { "The mouse is free" });
    redraw(NOW.get().top);
}

/// What the game's mouse gets of a message.
fn game_mouse(m: u32, w: usize, l: isize, rest: (f32, f32)) {
    let side = if w >> 16 & 1 != 0 { input::BTN_SIDE } else { input::BTN_EXTRA };
    let (button, down) = match m {
        0x200 => {
            let (w, h) = inner(NOW.get().screen);
            let p = point(l);
            let (dx, dy) = (p.0 - (w / 2) as f32, p.1 - (h / 2) as f32);
            if (dx, dy) != (0.0, 0.0) {
                // (As far as the hand would move the PC's cursor there.)
                let k = shape().0 as f32 / w.max(1) as f32 / input::gain() as f32;
                let (x, y) = (dx * k + rest.0, dy * k + rest.1);
                GAME.set(Some((x.fract(), y.fract())));
                input::post(Host::Steps(x as i32, y as i32));
                let m = middle();
                unsafe {
                    if IsWindowVisible(NOW.get().top) != 0 {
                        SetCursorPos(m[0], m[1]);
                    }
                }
            }
            return;
        }
        0x20 => {
            unsafe { SetCursor(std::ptr::null_mut()) };
            return;
        }
        0x201 | 0x203 => (input::BTN_LEFT, true),
        0x202 => (input::BTN_LEFT, false),
        0x204 | 0x206 => (input::BTN_RIGHT, true),
        0x205 => (input::BTN_RIGHT, false),
        0x207 | 0x209 => (input::BTN_MIDDLE, true),
        0x208 => (input::BTN_MIDDLE, false),
        0x20b | 0x20d => (side, true),
        0x20c => (side, false),
        _ => return,
    };
    input::post(Host::Press(button, down));
}

fn stop_looking() {
    let was = KEYS.with_borrow(Map::looking);
    if was {
        KEYS.with_borrow_mut(Map::let_go);
        input::post(Host::Release);
        follow_look(true);
    }
}

/// A key of the PC's. True if it is not for Android's keyboard.
pub fn key(code: u16, down: bool) -> bool {
    if !NOW.get().editor.is_null() {
        if down {
            edit_key(code);
        }
        return true;
    }
    if GAME.get().is_some() {
        const RIGHT_CTRL: u16 = 97;
        match code {
            RIGHT_CTRL if down => play(false),
            RIGHT_CTRL => {}
            input::KEY_BACK => input::post(Host::Key(input::KEY_ESC, down)),
            _ => input::post(Host::Key(code, down)),
        }
        return true;
    }
    let was = KEYS.with_borrow(Map::looking);
    let Some(events) = KEYS.with_borrow_mut(|k| k.key(code, down, aspect())) else { return false };
    give(events);
    follow_look(was);
    true
}

/// The mouse over the screen, before Android gets it. True if used.
pub fn mouse(m: u32, w: usize, l: isize) -> bool {
    if let Some(rest) = GAME.get() {
        game_mouse(m, w, l, rest);
        return true;
    }
    if matches!(m, 0x201 | 0x204 | 0x207) {
        close_menu();
    }
    let looking = KEYS.with_borrow(Map::looking);
    let button = match m {
        0x201 | 0x202 | 0x203 => input::BTN_LEFT,
        0x204..=0x206 => input::BTN_RIGHT,
        0x207..=0x209 => input::BTN_MIDDLE,
        0x200 if looking => {
            let (w, h) = inner(NOW.get().screen);
            let p = point(l);
            let (dx, dy) = (p.0 - (w / 2) as f32, p.1 - (h / 2) as f32);
            if (dx, dy) != (0.0, 0.0) {
                give(KEYS.with_borrow_mut(|k| k.motion(dx / w as f32, dy / h as f32)));
                let m = middle();
                unsafe { SetCursorPos(m[0], m[1]) };
            }
            return true;
        }
        0x20 if looking => {
            unsafe { SetCursor(std::ptr::null_mut()) };
            return true;
        }
        _ => return false,
    };
    let down = matches!(m, 0x201 | 0x203 | 0x204 | 0x206 | 0x207 | 0x209);
    match KEYS.with_borrow_mut(|k| k.key(button, down, aspect())) {
        Some(events) => {
            give(events);
            true
        }
        None => false,
    }
}

const CHIPS: [&str; 5] = ["+ Key", "+ Stick", "+ Look", "Clear", "Done"];

fn chips(w: f32) -> Vec<(usize, Area)> {
    let each = ((w - 12.0) / 5.0).min(84.0);
    let from = (w - 5.0 * each) / 2.0;
    (0..5).map(|i| (i, Area::new(from + i as f32 * each + 3.0, 10.0, each - 6.0, 30.0))).collect()
}

fn open_editor() {
    let n = NOW.get();
    if !n.editor.is_null() || n.screen.is_null() {
        return;
    }
    stop_looking();
    KEYS.with_borrow_mut(Map::let_go);
    unsafe {
        // WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW; WS_POPUP
        let e = CreateWindowExW(0x0808_0080, wide("HyperFluidKeys").as_ptr(), [0].as_ptr(), 0x8000_0000, 0, 0, 1, 1, n.top, std::ptr::null_mut(), GetModuleHandleW(std::ptr::null()), std::ptr::null_mut());
        set(|n| (n.editor, n.chosen, n.drag, n.next) = (e, None, false, 0));
        draw_editor();
        ShowWindow(e, 4);
    }
    say("Editing keys");
}

fn close_editor() {
    let e = NOW.get().editor;
    set(|n| (n.editor, n.chosen) = (std::ptr::null_mut(), None));
    unsafe { DestroyWindow(e) };
    KEYS.with_borrow_mut(|k| {
        k.all.retain(|c| !matches!(c, Control::Tap { key: 0, .. }));
        k.on = !k.all.is_empty();
    });
    save_keys();
    say("Keys saved");
}

/// Half the width and height of a control's picture.
fn extent(c: &Control, w: f32, h: f32) -> (f32, f32) {
    match c {
        Control::Tap { .. } => {
            let half = (c.label().chars().count() as f32 * 4.5 + 10.0).max(20.0);
            (half, 20.0)
        }
        Control::Stick { r, .. } => (r * w.min(h), r * w.min(h)),
        Control::Look { .. } => (48.0, 26.0),
    }
}

fn draw_editor() {
    let n = NOW.get();
    let (w, h) = inner(n.screen);
    if w < 1 || h < 1 {
        return;
    }
    let (fw, fh) = (w as f32, h as f32);
    let mut c = Canvas::new(w as usize, h as usize);
    c.fill(Area::new(0.0, 0.0, fw, fh).grown(2.0), 0.0, Ink(0x0b0a0c, 0.6));
    KEYS.with_borrow(|k| {
        for (i, x) in k.all.iter().enumerate() {
            let (px, py) = x.place();
            let (ex, ey) = extent(x, fw, fh);
            let a = Area::new(px * fw - ex, py * fh - ey, 2.0 * ex, 2.0 * ey);
            let on = n.chosen == Some(i);
            c.fill(a, ex.min(ey), Ink(if on { ACCENT } else { 0x2b2730 }, if on { 0.55 } else { 0.85 }));
            c.outline(a, ex.min(ey), 1.5, Ink(WHITE, if on { 0.95 } else { 0.45 }));
            if let Control::Stick { keys, .. } = x {
                let far = ex - 14.0;
                for (k, (dx, dy)) in keys.iter().zip([(0.0, -1.0), (-1.0, 0.0), (0.0, 1.0), (1.0, 0.0)]) {
                    let (cx, cy) = (px * fw + dx * far, py * fh + dy * far);
                    text(&mut c, &crate::keymap::name(*k), Area::new(cx - 22.0, cy - 10.0, 44.0, 20.0), 13.0, true, Ink(WHITE, 1.0), Align::Center);
                }
            } else {
                text(&mut c, &x.label(), Area::new(a.x.max(0.0), a.y.max(0.0), a.w, a.h), 13.0, true, Ink(WHITE, 1.0), Align::Center);
            }
        }
        for (i, a) in chips(fw) {
            c.fill(a, 15.0, if i == 4 { Ink(0x2f6bff, 1.0) } else { Ink(0x3a353e, 0.96) });
            text(&mut c, CHIPS[i], a, 12.0, true, Ink(WHITE, 0.95), Align::Center);
        }
        let hint = match n.chosen.and_then(|i| k.all.get(i)) {
            None => "Add a key, or click where one should touch",
            Some(Control::Tap { .. }) => "Press its key. Drag to move, Delete to remove",
            Some(Control::Stick { .. }) => "Press up, left, down, right. Wheel: size",
            Some(Control::Look { .. }) => "Press the key that starts it. Wheel: speed",
        };
        text(&mut c, hint, Area::new(6.0, 44.0, fw - 12.0, 20.0), 12.0, false, Ink(WHITE, 0.8), Align::Center);
    });
    let Some(mut s) = Sheet::new(w, h) else { return };
    s.px().copy_from_slice(&c.px);
    let mut p = [0, 0];
    unsafe {
        ClientToScreen(n.screen, &mut p);
        let dc = GetDC(std::ptr::null_mut());
        // AC_SRC_OVER, all of it, with the picture's own alpha
        UpdateLayeredWindow(n.editor, dc, &p, &[w, h], s.dc, &[0, 0], 0, &[0, 0, 255, 1], 2);
        ReleaseDC(std::ptr::null_mut(), dc);
    }
}

fn add(c: Control) {
    let i = KEYS.with_borrow_mut(|k| {
        (k.all.len() < crate::keymap::MOST).then(|| {
            k.all.push(c);
            k.all.len() - 1
        })
    });
    if i.is_none() {
        say("Nine at most");
    }
    set(|n| (n.chosen, n.next) = (i.or(n.chosen), 0));
}

fn remove() {
    let chosen = NOW.get().chosen;
    KEYS.with_borrow_mut(|k| {
        if let Some(i) = chosen.filter(|i| *i < k.all.len()) {
            k.all.remove(i);
        }
    });
    set(|n| (n.chosen, n.drag) = (None, false));
}

fn edit_key(code: u16) {
    let n = NOW.get();
    match code {
        input::KEY_BACK => return close_editor(), // Escape
        111 => remove(),                          // Delete
        _ => {
            set_key(code);
        }
    }
    let _ = n;
    draw_editor();
}

fn set_key(code: u16) {
    let n = NOW.get();
    let more = KEYS.with_borrow_mut(|k| match n.chosen.and_then(|i| k.all.get_mut(i)) {
        Some(Control::Tap { key, .. } | Control::Look { key, .. }) => {
            *key = code;
            false
        }
        Some(Control::Stick { keys, .. }) => {
            keys[n.next % 4] = code;
            true
        }
        None => false,
    });
    if more {
        set(|n| n.next = (n.next + 1) % 4);
    }
}

unsafe extern "system" fn editor_proc(h: Handle, m: u32, w: usize, l: isize) -> isize {
    let (cw, ch) = inner(NOW.get().screen);
    let (fw, fh) = (cw.max(1) as f32, ch.max(1) as f32);
    let p = point(l);
    let hit = |p: (f32, f32)| KEYS.with_borrow(|k| {
        k.all.iter().rposition(|c| {
            let ((x, y), (ex, ey)) = (c.place(), extent(c, fw, fh));
            (p.0 - x * fw).abs() <= ex && (p.1 - y * fh).abs() <= ey
        })
    });
    match m {
        0x201 | 0x203 => {
            if let Some((i, _)) = chips(fw).into_iter().find(|c| c.1.has(p.0, p.1)) {
                match i {
                    0 => add(Control::Tap { key: 0, x: 0.5, y: 0.5 }),
                    1 => add(Control::Stick { keys: [17, 30, 31, 32], x: 0.2, y: 0.72, r: 0.16 }),
                    2 => add(Control::Look { key: 56, x: 0.65, y: 0.45, speed: 1.0 }),
                    3 => {
                        KEYS.with_borrow_mut(|k| k.all.clear());
                        set(|n| n.chosen = None);
                    }
                    _ => {
                        close_editor();
                        return 0;
                    }
                }
            } else if let Some(i) = hit(p) {
                set(|n| (n.chosen, n.drag, n.next) = (Some(i), true, 0));
                unsafe { SetCapture(h) };
            } else {
                add(Control::Tap { key: 0, x: p.0 / fw, y: p.1 / fh });
            }
            draw_editor();
        }
        0x200 if NOW.get().drag => {
            let i = NOW.get().chosen;
            KEYS.with_borrow_mut(|k| {
                if let Some(c) = i.and_then(|i| k.all.get_mut(i)) {
                    c.put((p.0 / fw, p.1 / fh));
                }
            });
            draw_editor();
        }
        0x202 => {
            set(|n| n.drag = false);
            unsafe { ReleaseCapture() };
        }
        0x204 => {
            // The right button, or a side one: it can be a control's too.
            if let Some(i) = hit(p) {
                set(|n| n.chosen = Some(i));
                set_key(input::BTN_RIGHT);
                draw_editor();
            }
        }
        0x20a => {
            let i = NOW.get().chosen;
            KEYS.with_borrow_mut(|k| {
                if let Some(c) = i.and_then(|i| k.all.get_mut(i)) {
                    c.resize((w >> 16) as i16 as f32 / 120.0);
                }
            });
            draw_editor();
        }
        0x21 => return 3, // MA_NOACTIVATE
        _ => return unsafe { DefWindowProcW(h, m, w, l) },
    }
    0
}

/// The wheel, while the editor is open (Windows gives it to the window with
/// the focus).
pub fn wheel(w: usize, l: isize) -> bool {
    if GAME.get().is_some() {
        input::post(Host::Turn((w >> 16) as i16 as i32));
        return true;
    }
    let e = NOW.get().editor;
    if e.is_null() {
        return false;
    }
    unsafe { editor_proc(e, 0x20a, w, l) };
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_has_its_place() {
        for (w, h, shape, light, desktop) in [(360, 780, (720, 1560), true, false), (780, 360, (1560, 720), true, false), (1440, 810, (1440, 810), true, true), (300, 650, (720, 1560), false, false)] {
            let (w, h) = ((w + EXTRA.0) as f32, (h + EXTRA.1) as f32);
            let l = layout(w, h, shape, light, desktop);
            assert!((l.screen.w - (w - EXTRA.0 as f32)).abs() < 1.0 && (l.screen.h - (h - EXTRA.1 as f32)).abs() < 1.0);
            for (i, (b, a)) in l.buttons.iter().enumerate() {
                assert!(a.x >= 0.0 && a.x + a.w <= w && a.y >= 0.0 && a.y + a.h <= h, "{b:?} is outside");
                let (cx, cy) = a.center();
                assert!(l.buttons[..i].iter().all(|o| !o.1.has(cx, cy)) && !l.screen.has(cx, cy), "{b:?} is covered");
            }
            assert_eq!(l.buttons.iter().any(|b| b.0 == Btn::Shake), light);
            let y = |k: Btn| l.buttons.iter().find(|b| b.0 == k).unwrap().1.y;
            assert!(y(Btn::Menu) < y(Btn::Back) && y(Btn::Recent) + 45.0 > l.bar.y + l.bar.h, "Android's own are at the bottom");
            assert_eq!(l.buttons.iter().any(|b| b.0 == Btn::Mode), light);
            assert_eq!(l.buttons.iter().any(|b| b.0 == Btn::Turn), light && !desktop);
        }
    }
}
