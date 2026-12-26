//! The manager's window: the instances as tabs along the top, a menu of the
//! chosen one's pages at the left, and the page. Every change draws it all
//! anew; drawing also notes what can be clicked where ([`App::spots`]).

use crate::config::{self, Gpu, Home, Instance, Settings};
use crate::win::{self, Align, Canvas, Handle, RectF};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

const BACK: u32 = 0xff0f_1724;
const SIDE: u32 = 0xff17_233a;
const PANEL: u32 = 0xff18_2438;
const WELL: u32 = 0xff0c_1320;
const LINE: u32 = 0xff2a_3a56;
const BLUE: u32 = 0xff2a_6fdb;
const TEAL: u32 = 0xff2f_c9d0;
const VIOLET: u32 = 0xff5b_4bf0;
const TEXT: u32 = 0xffee_f3fb;
const SOFT: u32 = 0xffb6_c3d8;
const DIM: u32 = 0xff8a_99b4;
const GREEN: u32 = 0xff3a_d29f;
const RED: u32 = 0xffe2_5563;
const AMBER: u32 = 0xffe8_b04a;

const TABS: f32 = 46.0;
const MENU: f32 = 216.0;
const FOOT: f32 = 40.0;
/// Seconds of use kept for the graph.
const HISTORY: usize = 120;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Page {
    Dashboard,
    Processor,
    Graphics,
    Screen,
    Model,
    General,
    Storage,
    Pc,
    Settings,
    New,
}

/// What a click does.
#[derive(Clone)]
enum Act {
    Choose(PathBuf),
    Go(Page),
    /// Turn it on, as a desktop or as a phone.
    Start(bool),
    Show,
    Stop,
    Delete,
    Set(Instance),
    /// Keep what was changed, or not.
    Save,
    Undo,
    Create,
    OpenFolder(PathBuf),
    OpenLog,
    PickAndroid,
    PickImage,
    PickAngle,
}

struct Shown {
    dir: PathBuf,
    i: Instance,
    /// Its process, and whether its window is open yet.
    running: Option<(u32, bool)>,
    /// Its window has closed, and it writes down what it has.
    stopping: bool,
    /// Its window is closed, and it is paused.
    kept: bool,
}

/// How much of the PC an instance used: each second's share of the whole
/// processor (0..1), and memory now.
#[derive(Default)]
struct Use {
    pid: u32,
    last: Option<(Instant, f64)>,
    cpu: VecDeque<f32>,
    memory: u64,
}

struct App {
    home: Home,
    settings: Settings,
    list: Vec<Shown>,
    chosen: Option<PathBuf>,
    cards: Vec<(String, u64)>,
    ram: u32,
    threads: u32,
    page: Page,
    /// The instance being made.
    draft: Instance,
    /// The chosen one with changes that aren't saved yet.
    edit: Option<Instance>,
    /// The name being typed.
    name: String,
    using: HashMap<PathBuf, Use>,
    /// Processes whose window was open once.
    opened: HashSet<u32>,
    /// Size of each instance's files, counted aside; `None` while it is.
    sizes: Arc<Mutex<HashMap<PathBuf, Option<u64>>>>,
    spots: Vec<(RectF, Act)>,
    mouse: (f32, f32),
    /// How far the tabs are scrolled, and can be.
    scroll: f32,
    over: f32,
    problem: String,
    /// The PC's memory that is free, in bytes; how busy its processors are,
    /// of 1; and what that was counted from.
    free: u64,
    busy: f32,
    times: (u64, u64),
}

thread_local!(static APP: RefCell<Option<App>> = const { RefCell::new(None) });

pub fn main() {
    let home = Home::find();
    let mut settings = home.settings();
    // What lies beside this program needs no choosing.
    if settings.android.is_none() {
        settings.android = beside("android").filter(|d| config::is_android(d));
    }
    if settings.image.is_none() {
        settings.image = beside("image").filter(|d| config::is_image(d));
    }
    if settings.angle.is_none() {
        settings.angle = beside("angle").filter(|d| config::is_angle(d));
    }
    if settings.angle.is_none() {
        settings.angle = std::env::var_os("HF_ANGLE_DIR").map(PathBuf::from).filter(|d| config::is_angle(d));
    }
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()) as u32;
    let mut a = App {
        home,
        settings,
        list: vec![],
        chosen: None,
        cards: win::cards(),
        ram: win::ram_gb(),
        threads,
        page: Page::Dashboard,
        draft: Instance::default(),
        edit: None,
        name: String::new(),
        using: HashMap::new(),
        opened: HashSet::new(),
        sizes: Default::default(),
        spots: vec![],
        mouse: (-1.0, -1.0),
        scroll: 0.0,
        over: 0.0,
        problem: String::new(),
        free: win::free_ram(),
        busy: 0.0,
        times: win::pc_times(),
    };
    a.refresh();
    if a.list.is_empty() {
        a.go(Page::New);
    }
    APP.set(Some(a));
    win::run("HyperFluid Manager", 1080, 760, window);
}

fn beside(name: &str) -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.with_file_name(name))
}

unsafe extern "system" fn window(h: Handle, m: u32, w: usize, l: isize) -> isize {
    let at = || ((l & 0xffff) as i16 as f32 / win::scale(h), (l >> 16 & 0xffff) as i16 as f32 / win::scale(h));
    // (Windows calls this from inside a message box or a picker too, which
    // are open while the app is in use: then only drawing waits.)
    let with = |f: &mut dyn FnMut(&mut App)| {
        APP.with(|a| {
            if let Ok(mut a) = a.try_borrow_mut() {
                if let Some(a) = a.as_mut() {
                    f(a);
                }
            }
        })
    };
    match m {
        0x0f => win::paint(h, |c| with(&mut |a| a.draw(c))),
        0x14 => return 1, // WM_ERASEBKGND: drawn whole
        0x05 => win::redraw(h),
        0x02 => unsafe { win::PostQuitMessage(0) },
        0x10 => {
            // WM_CLOSE
            let Some(mut a) = APP.take() else { return 0 };
            let go = a.settle(h);
            APP.set(Some(a));
            if go {
                return unsafe { win::DefWindowProcW(h, m, w, l) };
            }
        }
        0x24 => {
            // WM_GETMINMAXINFO: the smallest size, its fourth point
            let k = win::scale(h);
            let p = l as *mut i32;
            unsafe {
                *p.add(6) = (960.0 * k) as i32;
                *p.add(7) = (740.0 * k) as i32;
            }
        }
        0x113 => {
            with(&mut |a| {
                a.refresh();
                a.measure();
            });
            win::redraw(h);
        }
        0x200 => with(&mut |a| {
            let hot = |a: &App| a.spots.iter().rposition(|s| s.0.has(a.mouse.0, a.mouse.1));
            let was = hot(a);
            a.mouse = at();
            if hot(a) != was {
                win::redraw(h);
            }
        }),
        0x20 if l & 0xffff == 1 => {
            // WM_SETCURSOR, over the contents
            let mut over = false;
            with(&mut |a| over = a.spots.iter().any(|s| s.0.has(a.mouse.0, a.mouse.1)));
            if over {
                win::hand_cursor();
                return 1;
            }
            return unsafe { win::DefWindowProcW(h, m, w, l) };
        }
        0x202 => {
            let (x, y) = at();
            let mut act = None;
            with(&mut |a| act = a.spots.iter().rev().find(|s| s.0.has(x, y)).map(|s| s.1.clone()));
            if let Some(act) = act {
                perform(h, act);
            }
        }
        0x20a => with(&mut |a| {
            a.scroll = (a.scroll - (w >> 16) as i16 as f32 * 0.6).clamp(0.0, a.over);
            win::redraw(h);
        }),
        0x102 => {
            let c = char::from_u32(w as u32).unwrap_or('\0');
            let mut act = None;
            with(&mut |a| {
                let typing = matches!(a.page, Page::New | Page::General);
                if let (Page::Screen, Some(mut i)) = (a.page, a.edit.clone().or(a.current().map(|s| s.i.clone())).filter(|i| i.size == config::CUSTOM)) {
                    let own = &mut i.custom[i.desktop as usize];
                    match c.to_ascii_lowercase() {
                        '\x08' => _ = own.pop(),
                        c @ ('0'..='9' | 'x' | '@') if own.len() < 14 => own.push(c),
                        _ => {}
                    }
                    if !matches!(c, '\r' | '\x1b') {
                        a.edit = Some(i);
                    }
                }
                match c {
                    '\r' if a.page == Page::New => act = Some(Act::Create),
                    '\r' if typing || a.page == Page::Screen => act = Some(Act::Save),
                    '\x1b' if a.chosen.is_some() => act = Some(Act::Go(Page::Dashboard)),
                    '\x08' if typing => _ = a.name.pop(),
                    c if typing && !c.is_control() && a.name.chars().count() < 40 => a.name.push(c),
                    _ => {}
                }
            });
            if let Some(act) = act {
                perform(h, act);
            }
            win::redraw(h);
        }
        _ => return unsafe { win::DefWindowProcW(h, m, w, l) },
    }
    0
}

/// Do what was clicked. Questions are asked with the app put aside.
fn perform(h: Handle, act: Act) {
    let Some(mut a) = APP.take() else { return };
    a.problem.clear();
    match act {
        Act::Choose(dir) => {
            if a.chosen.as_ref() != Some(&dir) {
                if !a.settle(h) {
                    APP.set(Some(a));
                    return;
                }
                a.chosen = Some(dir);
                a.forget();
            }
            // (A page about the PC or a new instance isn't this one's.)
            let page = if matches!(a.page, Page::New | Page::Pc | Page::Settings) { Page::Dashboard } else { a.page };
            a.go(page);
        }
        Act::Go(Page::New) if !a.settle(h) => {}
        Act::Go(p) => a.go(p),
        Act::Set(i) if a.page == Page::New => a.draft = i,
        Act::Set(i) => a.edit = Some(i),
        Act::Save => _ = a.save(),
        Act::Undo => a.forget(),
        Act::Create => {
            if a.name_fits(None) {
                a.draft.name = a.name.trim().into();
                match a.home.create(&a.draft) {
                    Ok(dir) => {
                        a.chosen = Some(dir);
                        a.forget();
                        a.refresh();
                        a.go(Page::Dashboard);
                    }
                    Err(e) => a.problem = format!("It could not be created: {e}"),
                }
            }
        }
        // (Not without what was just changed.)
        Act::Start(_) if !a.settle(h) => {}
        Act::Start(desktop) => {
            if let Err(e) = a.start(desktop) {
                a.problem = e;
            }
        }
        Act::Show => {
            if let Some((pid, _)) = a.current().and_then(|s| s.running) {
                match (win::kept_window(pid), win::phone_window(pid)) {
                    (Some(w), _) => win::wake_window(w, pid),
                    (_, Some(w)) => win::show_window(w),
                    _ => {}
                }
            }
        }
        Act::Stop => {
            if let Some((dir, pid)) = a.current().and_then(|s| Some((s.dir.clone(), s.running?.0))) {
                match win::phone_window(pid).or(win::kept_window(pid)) {
                    Some(w) => win::close_window(w),
                    None if win::ask(h, "This instance is still starting. Stop it anyway?") => {
                        // (It may have ended, or opened, while being asked.)
                        match (running(&dir), win::phone_window(pid)) {
                            (Some(p), None) if p == pid => win::end_process(pid),
                            (_, Some(w)) => win::close_window(w),
                            _ => {}
                        }
                    }
                    None => {}
                }
            }
        }
        Act::Delete => {
            if let Some((dir, name)) = a.current().map(|s| (s.dir.clone(), s.i.name.clone())) {
                let text = format!("Delete \"{name}\" with its apps, accounts and files?\n\nIt goes to the Recycle Bin if it fits there; otherwise Windows asks before deleting it for good.");
                if win::ask(h, &text) {
                    if running(&dir).is_some() {
                        a.problem = "It is running: stop it first.".into();
                    } else if !win::recycle(h, &dir) {
                        a.problem = format!("\"{name}\" was not deleted.");
                    }
                }
            }
        }
        Act::OpenFolder(dir) => _ = Command::new("explorer").arg(dir).spawn(),
        Act::OpenLog => {
            if let Some(s) = a.current() {
                let _ = Command::new("notepad").arg(s.dir.join("log.txt")).spawn();
            }
        }
        Act::PickAndroid => {
            if let Some(d) = win::pick_folder(h, "Choose the folder with Android's unpacked system (it has a \"system\" folder in it)") {
                if config::is_android(&d) {
                    a.settings.android = Some(d);
                    a.keep_settings();
                } else {
                    a.problem = "There is no Android in that folder (no system\\bin\\init).".into();
                }
            }
        }
        Act::PickImage => {
            if let Some(d) = win::pick_folder(h, "Choose the folder with Google's Android image (it has system.img and kernel-ranchu in it)") {
                if config::is_image(&d) {
                    a.settings.image = Some(d);
                    a.keep_settings();
                } else {
                    a.problem = "There is no Android image in that folder (system.img, kernel-ranchu, ramdisk.img and encryptionkey.img).".into();
                }
            }
        }
        Act::PickAngle => {
            if let Some(d) = win::pick_folder(h, "Choose the folder with libEGL.dll and libGLESv2.dll") {
                if config::is_angle(&d) {
                    a.settings.angle = Some(d);
                    a.keep_settings();
                } else {
                    a.problem = "libEGL.dll and libGLESv2.dll aren't both in that folder.".into();
                }
            }
        }
    }
    a.refresh();
    APP.set(Some(a));
    win::redraw(h);
}

/// The process an instance runs as. `running` names it: its number, and
/// when it was made (numbers are used again).
fn running(dir: &Path) -> Option<u32> {
    let text = fs::read_to_string(dir.join("running")).ok()?;
    let (pid, made) = text.split_once(' ')?;
    let pid = pid.parse().ok()?;
    (win::process_time(pid)? == made.parse::<u64>().ok()?).then_some(pid)
}

/// Bytes in a folder.
fn folder_size(dir: &Path) -> u64 {
    fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.metadata().map_or(0, |m| if m.is_dir() { folder_size(&e.path()) } else { win::file_size(&e.path()) })).sum()
}

/// "640 MB", "2.9 GB".
fn bytes(n: u64) -> String {
    let mb = n as f64 / (1 << 20) as f64;
    if mb < 1000.0 { format!("{mb:.0} MB") } else { format!("{:.1} GB", mb / 1024.0) }
}

/// "just now", "5 minutes ago"...
fn ago(t: SystemTime) -> String {
    let m = t.elapsed().map_or(0, |d| d.as_secs() / 60);
    let say = |n: u64, what: &str| format!("{n} {what}{} ago", if n == 1 { "" } else { "s" });
    match m {
        0 => "Just now".into(),
        1..60 => say(m, "minute"),
        60..1440 => say(m / 60, "hour"),
        _ => say(m / 1440, "day"),
    }
}

/// A color between two, `t` of the way.
fn mix(a: u32, b: u32, t: f32) -> u32 {
    (0..4).map(|k| ((a >> (8 * k) & 255) as f32 * (1.0 - t) + (b >> (8 * k) & 255) as f32 * t) as u32).enumerate().map(|(k, v)| v << (8 * k)).sum()
}

/// A folder, the way Windows writes it.
fn shown(p: &std::path::Path) -> String {
    p.display().to_string().replace('/', "\\")
}

/// "4 GB", "1.5 GB" (to the nearest half).
fn gb(mb: u32) -> String {
    let halves = (mb + 256) / 512;
    format!("{}{} GB", halves / 2, if halves % 2 == 1 { ".5" } else { "" })
}

fn gpu_name(g: &Gpu) -> String {
    match g {
        Gpu::Auto => "Automatic".into(),
        Gpu::Software => "None".into(),
        Gpu::Card(n) => n.replace("(R)", "").replace("(TM)", "").split_whitespace().collect::<Vec<_>>().join(" "),
    }
}

fn screen_size(i: &Instance) -> String {
    i.screen().split('@').next().unwrap().replace('x', " × ")
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> RectF {
    RectF { x, y, w, h }
}

impl App {
    fn current(&self) -> Option<&Shown> {
        self.list.iter().find(|s| Some(&s.dir) == self.chosen.as_ref())
    }

    fn go(&mut self, p: Page) {
        let was = std::mem::replace(&mut self.page, p);
        if p == Page::New {
            let names: Vec<_> = self.list.iter().map(|s| s.i.name.clone()).collect();
            self.name = (1..).map(|n| if n == 1 { "Phone".to_string() } else { format!("Phone {n}") }).find(|n| config::check_name(n, &names).is_ok()).unwrap();
            self.draft = Instance::default().of_kind(self.settings.image.is_some() || self.settings.android.is_none(), self.classic_ram());
        } else if was == Page::New {
            self.forget();
        }
        if let (Page::Dashboard | Page::Storage, Some(dir)) = (p, self.chosen.clone()) {
            self.count(dir);
        }
    }

    /// The chosen instance as it was last saved.
    fn forget(&mut self) {
        self.edit = None;
        self.name = self.current().map(|s| s.i.name.clone()).unwrap_or_default();
    }

    /// The chosen instance with what was changed, if anything was.
    fn changed(&self) -> Option<Instance> {
        if self.page == Page::New {
            return None;
        }
        let s = &self.current()?.i;
        let i = Instance { name: self.name.trim().into(), ..self.edit.as_ref().unwrap_or(s).clone() };
        (i != *s).then_some(i)
    }

    /// Save what was changed. False if that can't be.
    fn save(&mut self) -> bool {
        let (Some(i), Some(dir)) = (self.changed(), self.chosen.clone()) else { return true };
        if !self.name_fits(Some(&dir)) {
            return false;
        }
        if i.size == config::CUSTOM && config::parse_screen(&i.custom[i.desktop as usize]).is_none() {
            self.problem = "The screen's size must look like 1600x900@160 (320 to 5120 pixels, 72 to 999 dpi).".into();
            return false;
        }
        if let Err(e) = config::save(&dir, &i) {
            self.problem = format!("It could not be saved: {e}");
            return false;
        }
        self.refresh();
        self.forget();
        true
    }

    /// Before leaving: ask about what isn't saved. False: stay.
    fn settle(&mut self, h: Handle) -> bool {
        if let Some(name) = self.changed().and(self.current()).map(|s| s.i.name.clone()) {
            if win::ask(h, &format!("Save the changes to \"{name}\"?")) {
                return self.save();
            }
            self.forget();
        }
        true
    }

    /// Count its files aside: there can be thousands.
    fn count(&self, dir: PathBuf) {
        let sizes = self.sizes.clone();
        if sizes.lock().unwrap().insert(dir.clone(), None) != Some(None) {
            std::thread::spawn(move || {
                let n = folder_size(&dir);
                sizes.lock().unwrap().insert(dir, Some(n));
            });
        }
    }

    fn classic_ram(&self) -> u32 {
        if self.ram < 8 { 2048 } else { 4096 }
    }

    /// Where the Android of instances of this kind is.
    fn system(&self, light: bool) -> Option<&Path> {
        if light { self.settings.image.as_deref() } else { self.settings.android.as_deref() }
    }

    fn refresh(&mut self) {
        let list = self.home.instances();
        let ran: Vec<_> = self.list.iter().filter(|s| s.running.is_some()).map(|s| s.dir.clone()).collect();
        let list = list.into_iter().map(|(dir, i)| (running(&dir).map(|p| (p, win::phone_window(p).is_some())), dir, i));
        self.list = list.map(|(running, dir, i)| {
            let kept = running.is_some_and(|r| win::kept_window(r.0).is_some());
            Shown { running, stopping: running.is_some_and(|r| !r.1 && !kept && self.opened.contains(&r.0)), kept, dir, i }
        }).collect();
        self.list.iter().filter(|s| s.running.is_none() && ran.contains(&s.dir)).for_each(|s| self.count(s.dir.clone()));
        self.opened = self.list.iter().filter_map(|s| s.running.filter(|r| r.1 || s.stopping || s.kept)).map(|r| r.0).collect();
        if self.current().is_none() {
            self.chosen = self.list.first().map(|s| s.dir.clone());
            if self.page != Page::New {
                self.forget();
            }
            match (&self.chosen, self.page) {
                (_, Page::New | Page::Pc | Page::Settings) => {}
                (Some(_), p) => self.go(p),
                (None, _) => self.go(Page::New),
            }
        }
    }

    /// Note what each running instance uses.
    fn measure(&mut self) {
        let now = win::pc_times();
        let all = now.1.saturating_sub(self.times.1);
        if all > 0 {
            self.busy = 1.0 - now.0.saturating_sub(self.times.0) as f32 / all as f32;
        }
        (self.free, self.times) = (win::free_ram(), now);
        for s in &self.list {
            let Some((pid, _)) = s.running else {
                self.using.remove(&s.dir);
                continue;
            };
            let Some((cpu, memory)) = win::process_use(pid) else { continue };
            let u = self.using.entry(s.dir.clone()).or_default();
            if u.pid != pid {
                *u = Use { pid, ..Default::default() };
            }
            let now = Instant::now();
            if let Some((t, was)) = u.last.replace((now, cpu)) {
                let share = (cpu - was) / now.duration_since(t).as_secs_f64().max(0.01) / self.threads as f64;
                u.cpu.push_back(share.clamp(0.0, 1.0) as f32);
                if u.cpu.len() > HISTORY {
                    u.cpu.pop_front();
                }
            }
            u.memory = memory;
        }
    }

    fn keep_settings(&mut self) {
        if let Err(e) = self.home.save_settings(&self.settings) {
            self.problem = format!("The settings could not be saved: {e}");
        }
    }

    /// Can the instance at `dir` (`None`: a new one) have the typed name?
    fn name_fits(&mut self, dir: Option<&PathBuf>) -> bool {
        let others: Vec<_> = self.list.iter().filter(|s| Some(&s.dir) != dir).map(|s| s.i.name.clone()).collect();
        let r = config::check_name(&self.name, &others);
        if let Err(e) = r {
            self.problem = e.into();
        }
        r.is_ok()
    }

    fn start(&mut self, desktop: bool) -> Result<(), String> {
        self.cards = win::cards();
        let Some(Shown { dir, i, .. }) = self.current() else { return Ok(()) };
        if running(dir).is_some() {
            return Ok(());
        }
        let i = &Instance { desktop, ..i.clone() };
        // (Remembered as its mode. If it can't be, it starts all the same.)
        let _ = config::save(dir, i);
        let hf = beside("hf.exe").filter(|p| p.is_file()).ok_or("hf.exe must be in the same folder as the manager.")?;
        let card = match &i.gpu {
            Gpu::Card(c) => self.cards.iter().find(|x| x.0 == *c).map(|x| x.1),
            _ => None,
        };
        let (args, env) = config::command(i, dir, &self.settings, card)?;
        // (Why a start was slow is often the PC, not the phone.)
        let mut log = fs::File::create(dir.join("log.txt")).map_err(|e| format!("Its log could not be written: {e}"))?;
        let _ = writeln!(log, "[manager] the PC: {} free, processors {:.0}% busy", bytes(win::free_ram()), self.busy * 100.0);
        let err = log.try_clone().map_err(|e| e.to_string())?;
        // CREATE_NO_WINDOW: its console, not the phone's window.
        let child = Command::new(hf).args(args).envs(env).current_dir(dir).stdin(std::process::Stdio::null()).stdout(log).stderr(err).creation_flags(0x0800_0000).spawn();
        let mut child = child.map_err(|e| format!("hf.exe did not start: {e}"))?;
        let made = win::process_time(child.id()).ok_or("The instance stopped at once. See its log.")?;
        if let Err(e) = fs::write(dir.join("running"), format!("{} {made}", child.id())) {
            // It could be neither shown nor stopped, and be started twice.
            let _ = child.kill();
            return Err(format!("It could not be started: {e}"));
        }
        Ok(())
    }

    fn hot(&self, r: RectF) -> bool {
        r.has(self.mouse.0, self.mouse.1)
    }

    /// A rounded button: filled, or only outlined.
    fn button(&mut self, c: &Canvas, r: RectF, label: &str, color: u32, filled: bool, act: Act) {
        let hot = self.hot(r);
        if filled {
            c.fill(r, r.h / 2.0, if hot { mix(color, 0xffff_ffff, 0.14) } else { color });
        } else {
            c.fill(r, r.h / 2.0, if hot { mix(PANEL, color, 0.3) } else { PANEL });
            c.outline(r, r.h / 2.0, color, 1.2);
        }
        c.text(label, r, 13.0, true, TEXT, Align::Center);
        self.spots.push((r, act));
    }

    fn draw(&mut self, c: &Canvas) {
        self.spots.clear();
        c.fill(rect(-4.0, -4.0, c.w + 8.0, c.h + 8.0), 0.0, BACK);
        self.draw_menu(c);
        self.draw_tabs(c);
        let area = rect(MENU + 28.0, TABS + 24.0, c.w - MENU - 56.0, c.h - TABS - FOOT - 24.0);
        match self.page {
            Page::New => self.draw_new(c, area),
            Page::Pc => self.draw_pc(c, area),
            Page::Settings => self.draw_settings(c, area),
            page => {
                let Some(s) = self.current() else { return };
                let (dir, saved, run) = (s.dir.clone(), s.i.clone(), s.running);
                let body = self.draw_head(c, area, &saved, run);
                let i = self.edit.clone().unwrap_or(saved);
                match page {
                    Page::Dashboard => self.draw_dashboard(c, body, &dir, &i, run),
                    Page::Processor => {
                        let mut y = self.processor(c, body, &i);
                        if i.light {
                            y = self.powers(c, body.x, y - 4.0, body.w, &i);
                        }
                        self.later(c, body.x, y, run.is_some());
                    }
                    Page::Graphics => {
                        let mut y = self.graphics(c, body, &i);
                        if i.light && i.gpu != Gpu::Software {
                            y += 4.0;
                            self.row(c, body, &mut y, "Vulkan (early version)", vec![("Off", !i.vulkan, Instance { vulkan: false, ..i.clone() }), ("On, for apps that need it", i.vulkan, Instance { vulkan: true, ..i.clone() })]);
                            c.text("Many games may not work with it yet. If an app shows a black picture, turn it off.", rect(body.x, y - 6.0, body.w, 20.0), 12.5, false, DIM, Align::Left);
                            y += 24.0;
                        }
                        self.later(c, body.x, y, run.is_some());
                    }
                    Page::Screen => self.draw_screen(c, body, &i, run),
                    Page::Model => self.draw_models(c, body, &i, run),
                    Page::General => self.draw_general(c, body, &i, run),
                    _ => self.draw_storage(c, body, &dir, run),
                }
            }
        }
        self.draw_foot(c);
        self.draw_save(c);
        if !self.problem.is_empty() {
            let r = rect(MENU + 28.0, c.h - FOOT - if self.changed().is_some() { 104.0 } else { 56.0 }, c.w - MENU - 56.0, 42.0);
            c.fill(r, 3.0, 0xff3d_1f2c);
            c.fill(rect(r.x, r.y, 3.0, r.h), 0.0, RED);
            c.text(&self.problem, rect(r.x + 18.0, r.y, r.w - 36.0, r.h), 13.0, false, TEXT, Align::Left);
        }
    }

    fn draw_tabs(&mut self, c: &Canvas) {
        c.fill(rect(0.0, 0.0, c.w, TABS), 0.0, WELL);
        let end = c.w - 130.0;
        let mut x = 12.0 - self.scroll;
        for s in &self.list {
            let name = &s.i.name;
            let state = match s.running {
                None => ("Off", DIM),
                _ if s.stopping => ("Stopping", AMBER),
                _ if s.kept => ("Paused", TEAL),
                Some((_, false)) => ("Starting", AMBER),
                Some((_, true)) => ("On", GREEN),
            };
            let (n, m) = (c.width(name, 13.0, true).min(170.0), c.width(state.0, 13.0, false));
            let r = rect(x, 0.0, n + m + 58.0, TABS);
            let on = Some(&s.dir) == self.chosen.as_ref() && self.page != Page::New;
            if r.x < end {
                let hot = r.has(self.mouse.0, self.mouse.1);
                c.text(name, rect(r.x + 14.0, 0.0, n + 4.0, TABS), 13.0, true, if on || hot { TEXT } else { SOFT }, Align::Left);
                c.arc(r.x + n + 30.0, TABS / 2.0 + 0.5, 4.0, 2.2, 0.0, 360.0, state.1);
                c.text(state.0, rect(r.x + n + 41.0, 0.0, m + 4.0, TABS), 13.0, false, if on { SOFT } else { DIM }, Align::Left);
                if on {
                    c.blend(rect(r.x + 8.0, TABS - 3.0, r.w - 16.0, 3.0), 0.0, BLUE, TEAL);
                }
                c.fill(rect(r.x + r.w, 15.0, 1.0, TABS - 30.0), 0.0, LINE);
                self.spots.push((rect(r.x, r.y, r.w.min(end - r.x), r.h), Act::Choose(s.dir.clone())));
            }
            x += r.w + 1.0;
        }
        self.over = (x + self.scroll - end).max(0.0);
        self.scroll = self.scroll.min(self.over);
        c.fill(rect(end, 0.0, c.w - end, TABS), 0.0, WELL);
        self.button(c, rect(c.w - 122.0, 9.0, 106.0, 28.0), "+  New", BLUE, self.page == Page::New, Act::Go(Page::New));
    }

    fn draw_menu(&mut self, c: &Canvas) {
        c.fill(rect(0.0, TABS, MENU, c.h - TABS), 0.0, SIDE);
        let mut y = TABS + 26.0;
        let instance = [('\u{e9d9}', "Dashboard", Page::Dashboard), ('\u{e950}', "Processor and memory", Page::Processor), ('\u{e7f4}', "Graphics card", Page::Graphics), ('\u{e740}', "Screen", Page::Screen), ('\u{e8ea}', "Phone model", Page::Model), ('\u{e70f}', "Name and mode", Page::General), ('\u{eda2}', "Storage", Page::Storage)];
        let program = [('\u{e977}', "This PC", Page::Pc), ('\u{e713}', "Settings", Page::Settings)];
        for (title, items) in [("INSTANCE", &instance[..]), ("PROGRAM", &program[..])] {
            if title == "INSTANCE" && self.list.is_empty() {
                continue;
            }
            c.text(title, rect(22.0, y, 180.0, 20.0), 11.0, true, DIM, Align::Left);
            y += 26.0;
            for &(icon, label, page) in items {
                let r = rect(10.0, y, MENU - 20.0, 34.0);
                let on = self.page == page;
                if on {
                    c.blend(r, 6.0, BLUE, mix(BLUE, SIDE, 0.45));
                } else if self.hot(r) {
                    c.fill(r, 6.0, mix(SIDE, BLUE, 0.22));
                }
                c.icon(icon, rect(18.0, y, 24.0, r.h), 15.0, if on { TEXT } else { DIM });
                c.text(label, rect(52.0, y, MENU - 66.0, r.h), 13.5, on, if on { TEXT } else { SOFT }, Align::Left);
                self.spots.push((r, Act::Go(page)));
                y += 36.0;
            }
            y += 20.0;
        }
    }

    fn draw_foot(&mut self, c: &Canvas) {
        let y = c.h - FOOT;
        c.fill(rect(0.0, y, c.w, FOOT), 0.0, WELL);
        let on = self.list.iter().filter(|s| s.running.is_some()).count();
        let n = self.list.len();
        c.text(&format!("{n} instance{}, {on} running", if n == 1 { "" } else { "s" }), rect(22.0, y, 300.0, FOOT), 12.0, false, SOFT, Align::Left);
        c.text(concat!("HyperFluid ", env!("CARGO_PKG_VERSION")), rect(c.w - 222.0, y, 200.0, FOOT), 12.0, false, DIM, Align::Right);
    }

    /// The instance's name and its buttons. Returns what is left below.
    fn draw_head(&mut self, c: &Canvas, a: RectF, i: &Instance, run: Option<(u32, bool)>) -> RectF {
        let (w, h) = if i.desktop { (30.0, 20.0) } else { (16.0, 28.0) };
        let icon = rect(a.x + 15.0 - w / 2.0, a.y + 18.0 - h / 2.0, w, h);
        c.outline(icon, 3.0, TEAL, 1.8);
        c.fill(rect(icon.x + w / 2.0 - 3.0, icon.y + h - 4.5, 6.0, 1.5), 0.0, TEAL);
        let n = c.text(&i.name, rect(a.x + 42.0, a.y, a.w - 380.0, 36.0), 21.0, true, TEXT, Align::Left);
        let system = self.system(i.light).and_then(config::android_version).unwrap_or("No Android chosen".into());
        let system = if i.light { system + ", light" } else { system };
        c.fill(rect(a.x + 42.0 + n + 12.0, a.y + 12.0, 1.0, 14.0), 0.0, LINE);
        c.text(&system, rect(a.x + 42.0 + n + 24.0, a.y + 1.0, 160.0, 36.0), 13.0, false, DIM, Align::Left);
        let right = a.x + a.w;
        match run {
            _ if self.current().is_some_and(|s| s.stopping) => _ = c.text("Saving…", rect(right - 120.0, a.y + 2.0, 120.0, 32.0), 13.5, true, AMBER, Align::Right),
            None if self.system(i.light).is_none() => {
                let (label, act) = if i.light { ("Choose Android's image", Act::PickImage) } else { ("Choose Android's files", Act::PickAndroid) };
                self.button(c, rect(right - 180.0, a.y + 2.0, 180.0, 32.0), label, BLUE, true, act)
            }
            // The mode it had last is the filled one.
            None => {
                self.button(c, rect(right - 272.0, a.y + 2.0, 130.0, 32.0), "Start phone", BLUE, !i.desktop, Act::Start(false));
                self.button(c, rect(right - 130.0, a.y + 2.0, 130.0, 32.0), "Start desktop", BLUE, i.desktop, Act::Start(true));
            }
            Some((_, open)) => {
                self.button(c, rect(right - 100.0, a.y + 2.0, 100.0, 32.0), "Stop", RED, false, Act::Stop);
                if self.current().is_some_and(|s| s.kept) {
                    self.button(c, rect(right - 230.0, a.y + 2.0, 120.0, 32.0), "Open", BLUE, true, Act::Show);
                } else if open {
                    self.button(c, rect(right - 230.0, a.y + 2.0, 120.0, 32.0), "Show window", BLUE, true, Act::Show);
                }
            }
        }
        rect(a.x, a.y + 54.0, a.w, a.h - 54.0)
    }

    fn draw_dashboard(&mut self, c: &Canvas, a: RectF, dir: &Path, i: &Instance, run: Option<(u32, bool)>) {
        let u = self.using.get(dir);
        // (The panel takes the height that the rest leaves.)
        let p = rect(a.x, a.y, a.w, (a.h - 204.0).clamp(236.0, 330.0));
        c.fill(p, 8.0, PANEL);
        // Memory, as a ring.
        c.text("Memory", rect(p.x + 20.0, p.y + 14.0, 160.0, 22.0), 14.0, true, TEXT, Align::Left);
        let r = ((p.h - 78.0) / 2.0).min(96.0);
        let (x, y) = (p.x + 134.0, p.y + 46.0 + (p.h - 62.0) / 2.0);
        c.arc(x, y, r, 12.0, 0.0, 360.0, 0xff24_3450);
        let used = u.map_or(0, |u| u.memory);
        let part = (used as f32 / ((i.most_mb() as u64) << 20) as f32).min(1.0);
        let steps = (part * 120.0).ceil() as u32;
        for k in 0..steps {
            // (Each a little longer, so that no gaps show.)
            c.arc(x, y, r, 12.0, k as f32 * 3.0, 3.6f32.min(part * 360.0 - k as f32 * 3.0 + 0.6), mix(VIOLET, TEAL, k as f32 / steps as f32));
        }
        let (top, big, low) = match run {
            None => ("Turned off", gb(i.most_mb()), "when it starts".to_string()),
            Some((_, open)) => (if self.current().is_some_and(|s| s.kept) { "Paused" } else if open { "In use" } else if self.current().is_some_and(|s| s.stopping) { "Stopping" } else { "Starting" }, bytes(used), format!("of {}", gb(i.most_mb()))),
        };
        c.text(top, rect(x - 70.0, y - 40.0, 140.0, 20.0), 12.5, false, SOFT, Align::Center);
        c.text(&big, rect(x - 70.0, y - 20.0, 140.0, 38.0), 26.0, true, if run.is_some() { TEXT } else { SOFT }, Align::Center);
        c.text(&low, rect(x - 70.0, y + 19.0, 140.0, 20.0), 12.5, false, DIM, Align::Center);
        // The processor, over time.
        let g = rect(p.x + 284.0, p.y + 54.0, p.w - 284.0 - 24.0, p.h - 96.0);
        c.text("Processor", rect(g.x, p.y + 14.0, 160.0, 22.0), 14.0, true, TEXT, Align::Left);
        let cpu = u.map(|u| &u.cpu).filter(|v| !v.is_empty());
        if let Some(v) = cpu {
            c.text(&format!("{:.0}% of this PC", v[v.len() - 1] * 100.0), rect(g.x + g.w - 200.0, p.y + 14.0, 200.0, 22.0), 13.5, true, TEAL, Align::Right);
            // The scale fits what is shown: 25, 50 or 100%.
            let most = v.iter().cloned().fold(0.0, f32::max);
            let scale = [0.24, 0.5, 1.0].into_iter().find(|s| most <= *s).unwrap_or(1.0);
            for k in 0..=2 {
                let y = (g.y + g.h * k as f32 / 2.0).round();
                c.fill(rect(g.x + 40.0, y, g.w - 40.0, 1.0), 0.0, LINE);
                c.text(&format!("{:.0}%", scale * 50.0 * (2 - k) as f32), rect(g.x, y - 9.0, 34.0, 18.0), 11.5, false, DIM, Align::Left);
            }
            let w = g.w - 40.0;
            let points: Vec<_> = v.iter().enumerate().map(|(k, s)| (g.x + g.w - (v.len() - 1 - k) as f32 * w / (HISTORY - 1) as f32, g.y + g.h * (1.0 - s / scale))).collect();
            if points.len() > 1 {
                c.graph(&points, g.y + g.h, TEAL, 0x302f_c9d0);
            }
            let &(px, py) = points.last().unwrap();
            c.fill(rect(px - 3.5, py - 3.5, 7.0, 7.0), 3.5, TEXT);
            c.text("2 minutes ago", rect(g.x + 40.0, g.y + g.h + 8.0, 120.0, 18.0), 11.5, false, DIM, Align::Left);
            c.text("Now", rect(g.x + g.w - 80.0, g.y + g.h + 8.0, 80.0, 18.0), 11.5, false, DIM, Align::Right);
        } else {
            // Nothing to show yet: say what will be.
            let y = p.y + p.h / 2.0;
            c.icon(if run.is_some() { '\u{e916}' } else { '\u{e7e8}' }, rect(g.x, y - 42.0, g.w, 40.0), 28.0, 0xff4a_5f85);
            // Then Windows makes room for it by moving other programs' memory to the disk.
            if run.is_none() && self.free < (i.most_mb() as u64 + 1024) << 20 {
                c.text(&format!("Only {} of the PC's memory is free: it may start slowly.", bytes(self.free)), rect(g.x, y + 32.0, g.w, 20.0), 12.5, false, AMBER, Align::Center);
                c.text("Closing other programs helps.", rect(g.x, y + 50.0, g.w, 20.0), 12.5, false, AMBER, Align::Center);
            }
            c.text(if run.is_some() { "Measuring…" } else { "Start it to see what it uses, second by second" }, rect(g.x, y + 6.0, g.w, 22.0), 13.5, false, SOFT, Align::Center);
        }

        // Its share of the PC.
        let y = p.y + p.h + 20.0;
        let w = (a.w - 32.0) / 2.0;
        let shares = [
            ("Processor cores", format!("{} of {}", i.cores, self.threads), i.cores as f32 / self.threads as f32, BLUE),
            ("Memory it may use", format!("{} of {} GB", gb(i.most_mb()), self.ram), i.most_mb() as f32 / 1024.0 / self.ram as f32, TEAL),
        ];
        for (k, (label, value, part, color)) in shares.into_iter().enumerate() {
            let x = a.x + k as f32 * (w + 32.0);
            c.text(label, rect(x, y, w, 20.0), 13.0, false, SOFT, Align::Left);
            c.text(&value, rect(x, y, w, 20.0), 13.0, true, TEXT, Align::Right);
            let r = rect(x, y + 28.0, w, 8.0);
            c.fill(r, 4.0, 0xff24_3450);
            c.blend(rect(r.x, r.y, (r.w * part.min(1.0)).max(8.0), r.h), 4.0, mix(color, VIOLET, 0.35), color);
        }

        // What else it is set to.
        let y = y + 58.0;
        let size = match self.sizes.lock().unwrap().get(dir) {
            Some(Some(n)) => bytes(*n),
            _ => "Counting…".into(),
        };
        let last = fs::metadata(dir.join("running")).and_then(|m| m.modified()).map_or("Never".into(), ago);
        let tiles = [
            ('\u{e7f4}', "Graphics card", gpu_name(&i.gpu), Page::Graphics),
            ('\u{e740}', "Screen", screen_size(i), Page::Screen),
            ('\u{eda2}', "Storage", size, Page::Storage),
            ('\u{e823}', "Last start", last, Page::Storage),
        ];
        let w = (a.w - 36.0) / 4.0;
        for (k, (icon, label, value, page)) in tiles.into_iter().enumerate() {
            let r = rect(a.x + k as f32 * (w + 12.0), y, w, 74.0);
            let hot = self.hot(r);
            c.fill(r, 8.0, if hot { mix(PANEL, BLUE, 0.25) } else { PANEL });
            c.icon(icon, rect(r.x + 14.0, r.y + 13.0, 18.0, 18.0), 14.0, TEAL);
            c.text(label, rect(r.x + 40.0, r.y + 12.0, w - 70.0, 20.0), 12.5, false, SOFT, Align::Left);
            c.icon('\u{e76c}', rect(r.x + w - 28.0, r.y + 13.0, 16.0, 18.0), 9.0, if hot { TEXT } else { DIM });
            c.text(&value, rect(r.x + 14.0, r.y + 40.0, w - 26.0, 22.0), 14.5, true, TEXT, Align::Left);
            self.spots.push((r, Act::Go(page)));
        }
    }

    /// Settings of a running instance count from its next start.
    fn later(&self, c: &Canvas, x: f32, y: f32, on: bool) {
        if on {
            c.fill(rect(x, y + 7.0, 6.0, 6.0), 3.0, AMBER);
            c.text("It is running: changes take effect the next time it starts.", rect(x + 14.0, y, 500.0, 20.0), 12.5, false, AMBER, Align::Left);
        }
    }

    /// A scale with stops: (label, what choosing it gives; `None`: it can't
    /// be).
    fn scale(&mut self, c: &Canvas, r: RectF, stops: Vec<(String, Option<Instance>)>, on: usize) {
        let (x, w, y) = (r.x + 14.0, r.w - 28.0, r.y + 14.0);
        let step = w / (stops.len() - 1) as f32;
        c.fill(rect(x, y - 3.0, w, 6.0), 3.0, 0xff24_3450);
        c.blend(rect(x, y - 3.0, (step * on as f32).max(6.0), 6.0), 3.0, BLUE, TEAL);
        for (k, (label, to)) in stops.into_iter().enumerate() {
            let at = x + step * k as f32;
            let spot = rect(at - step.min(90.0) / 2.0, r.y - 6.0, step.min(90.0), 58.0);
            let hot = to.is_some() && self.hot(spot);
            if k == on {
                c.fill(rect(at - 10.0, y - 10.0, 20.0, 20.0), 10.0, TEAL);
                c.fill(rect(at - 6.0, y - 6.0, 12.0, 12.0), 6.0, TEXT);
            } else {
                let s = if hot { 7.0 } else { 5.0 };
                c.fill(rect(at - s, y - s, s * 2.0, s * 2.0), s, if to.is_none() { 0xff24_3450 } else if k < on { TEAL } else { 0xff4a_5f85 });
            }
            c.text(&label, rect(at - 45.0, y + 16.0, 90.0, 20.0), 13.0, k == on, if k == on { TEXT } else if to.is_none() { 0xff47_546c } else { SOFT }, Align::Center);
            if let Some(i) = to {
                self.spots.push((spot, Act::Set(i)));
            }
        }
    }

    fn processor(&mut self, c: &Canvas, a: RectF, i: &Instance) -> f32 {
        let with = |f: &dyn Fn(&mut Instance)| {
            let mut n = i.clone();
            f(&mut n);
            n
        };
        let p = rect(a.x, a.y, a.w, 146.0);
        c.fill(p, 8.0, PANEL);
        c.text("CPU cores", rect(p.x + 20.0, p.y + 14.0, 200.0, 22.0), 14.0, true, TEXT, Align::Left);
        c.text(&format!("This PC has {}", self.threads), rect(p.x + p.w - 220.0, p.y + 14.0, 200.0, 22.0), 12.0, false, DIM, Align::Right);
        let stops = i.all_cores().iter().map(|&n| (n.to_string(), (n <= self.threads).then(|| with(&|i| i.cores = n)))).collect();
        self.scale(c, rect(p.x + 30.0, p.y + 50.0, p.w - 60.0, 50.0), stops, i.all_cores().iter().position(|n| *n == i.cores).unwrap());
        let (note, color) = if i.light { ("With 4 a phone starts sooner; one that is idle hardly uses any.", DIM) } else { ("Android runs on 1 core in this version. A higher choice is kept for when more work.", AMBER) };
        c.text(note, rect(p.x + 20.0, p.y + 112.0, p.w - 40.0, 20.0), 12.0, false, color, Align::Left);
        let p = rect(a.x, a.y + 158.0, a.w, 146.0);
        c.fill(p, 8.0, PANEL);
        c.text("Memory", rect(p.x + 20.0, p.y + 14.0, 200.0, 22.0), 14.0, true, TEXT, Align::Left);
        c.text(&format!("This PC has {} GB", self.ram), rect(p.x + p.w - 220.0, p.y + 14.0, 200.0, 22.0), 12.0, false, DIM, Align::Right);
        let stops = i.all_ram().iter().map(|&n| (gb(n), (n < self.ram * 1024).then(|| with(&|i| i.ram_mb = n)))).collect();
        self.scale(c, rect(p.x + 30.0, p.y + 50.0, p.w - 60.0, 50.0), stops, i.all_ram().iter().position(|n| *n == i.ram_mb).unwrap());
        c.text(if i.light { "1.5 GB is enough for everyday apps. Drawing the screen takes up to 0.5 GB more of the PC's." } else { "Android 17 is best with 4 GB or more." }, rect(p.x + 20.0, p.y + 112.0, p.w - 40.0, 20.0), 12.0, false, DIM, Align::Left);
        p.y + p.h + 16.0
    }

    /// One of several: a row with a mark, a name and what it means.
    fn option(&mut self, c: &Canvas, r: RectF, label: &str, note: &str, on: bool, to: Instance) {
        if on {
            c.fill(r, 8.0, mix(PANEL, BLUE, 0.35));
            c.fill(rect(r.x + 6.0, r.y + 11.0, 3.0, r.h - 22.0), 1.5, TEAL);
        } else {
            c.fill(r, 8.0, if self.hot(r) { mix(PANEL, BLUE, 0.18) } else { PANEL });
        }
        let y = r.y + r.h / 2.0;
        c.arc(r.x + 24.0, y, 6.5, 1.6, 0.0, 360.0, if on { TEAL } else { DIM });
        if on {
            c.fill(rect(r.x + 20.5, y - 3.5, 7.0, 7.0), 3.5, TEAL);
        }
        let n = c.text(label, rect(r.x + 44.0, r.y, r.w - 56.0, r.h), 13.5, true, TEXT, Align::Left);
        // (Not cut short: whole or not at all.)
        if c.width(note, 12.5, false) < r.w - 74.0 - n {
            c.text(note, rect(r.x + 44.0 + n + 14.0, r.y, r.w - 58.0 - n, r.h), 12.5, false, DIM, Align::Left);
        }
        self.spots.push((r, Act::Set(to)));
    }

    fn graphics(&mut self, c: &Canvas, a: RectF, i: &Instance) -> f32 {
        let mut y = a.y;
        c.text("Graphics card", rect(a.x, y, 300.0, 22.0), 14.0, true, TEXT, Align::Left);
        y += 30.0;
        let mut all = vec![("Automatic".to_string(), "The one Windows prefers", Gpu::Auto)];
        all.extend(self.cards.iter().map(|x| (gpu_name(&Gpu::Card(x.0.clone())), "", Gpu::Card(x.0.clone()))));
        if matches!(&i.gpu, Gpu::Card(n) if !self.cards.iter().any(|x| x.0 == *n)) {
            all.push((gpu_name(&i.gpu), "Not in this PC any more", i.gpu.clone()));
        }
        all.push(("None".into(), "Drawn by the processor: slow, but works everywhere", Gpu::Software));
        for (name, note, gpu) in all {
            let on = i.gpu == gpu;
            self.option(c, rect(a.x, y, a.w, 40.0), &name, note, on, Instance { gpu, ..i.clone() });
            y += 44.0;
        }
        y + 12.0
    }

    /// Ways to use the PC, each a set of choices.
    fn powers(&mut self, c: &Canvas, x: f32, mut y: f32, w: f32, i: &Instance) -> f32 {
        c.text("Set for", rect(x, y, 300.0, 22.0), 14.0, true, TEXT, Align::Left);
        y += 28.0;
        for (name, note, (cores, ram_mb, fps, size)) in config::POWERS {
            let cores = if self.threads < 4 { 2 } else { cores };
            let to = Instance { cores, ram_mb, fps, size, ..i.clone() };
            self.option(c, rect(x, y, w, 38.0), name, note, *i == to, to);
            y += 43.0;
        }
        y + 4.0
    }

    /// Choices beside each other, under a title.
    fn row(&mut self, c: &Canvas, a: RectF, y: &mut f32, title: &str, all: Vec<(&str, bool, Instance)>) {
        c.text(title, rect(a.x, *y, a.w, 20.0), 13.5, true, TEXT, Align::Left);
        let w = (a.w - 8.0 * (all.len() - 1) as f32) / all.len() as f32;
        for (k, (name, on, to)) in all.into_iter().enumerate() {
            self.option(c, rect(a.x + k as f32 * (w + 8.0), *y + 25.0, w, 36.0), name, "", on, to);
        }
        *y += 72.0;
    }

    fn draw_screen(&mut self, c: &Canvas, a: RectF, i: &Instance, run: Option<(u32, bool)>) {
        let mut y = a.y - 6.0;
        let now = i.screen();
        let (size, dpi) = now.split_once('@').unwrap_or((&now, ""));
        let title = format!("Pixels: {} at {dpi} dpi", size.replace('x', " × "));
        let all = ["Fast", "Sharp", "2K", "4K", "Custom"].into_iter().enumerate().map(|(size, name)| {
            let mut to = Instance { size, ..i.clone() };
            let own = &mut to.custom[i.desktop as usize];
            if size == config::CUSTOM && own.is_empty() {
                *own = now.clone(); // (to begin with)
            }
            (name, i.size == size, to)
        }).collect();
        self.row(c, a, &mut y, &title, all);
        if i.size == config::CUSTOM {
            let r = rect(a.x, y - 4.0, 300.0, 36.0);
            let own = &i.custom[i.desktop as usize];
            c.fill(r, 6.0, WELL);
            c.outline(r, 6.0, if config::parse_screen(own).is_some() { BLUE } else { RED }, 1.3);
            let n = c.text(own, rect(r.x + 14.0, r.y, r.w - 28.0, r.h), 14.0, false, TEXT, Align::Left);
            c.fill(rect(r.x + 15.0 + n, r.y + 9.0, 1.4, 18.0), 0.0, TEAL);
            c.text("Type width x height @ dpi: 320 to 5120 pixels, 72 to 999 dpi", rect(r.x + 316.0, r.y, a.w - 316.0, r.h), 12.5, false, DIM, Align::Left);
            y += 40.0;
        } else {
            let names: &[(usize, &str)] = if i.desktop { &[(0, "Landscape"), (2, "Ultrawide")] } else { &[(0, "Portrait, as the phone"), (1, "Landscape"), (2, "Ultrawide")] };
            let is = if i.desktop && i.shape == 1 { 0 } else { i.shape };
            self.row(c, a, &mut y, "Shape", names.iter().map(|&(shape, n)| (n, is == shape, Instance { shape, ..i.clone() })).collect());
            self.row(c, a, &mut y, "Size of text and buttons", ["Smaller", "Normal", "Larger", "Largest"].into_iter().zip(config::SCALES).map(|(n, scale)| (n, i.scale == scale, Instance { scale, ..i.clone() })).collect());
        }
        if i.light {
            let names: Vec<_> = config::FPS.iter().map(|f| f.to_string()).collect();
            self.row(c, a, &mut y, "Frames per second, at most", names.iter().zip(config::FPS).map(|(n, fps)| (n.as_str(), i.fps == fps, Instance { fps, ..i.clone() })).collect());
        }
        let half = rect(a.x, 0.0, (a.w - 24.0) / 2.0, 0.0);
        let mut z = y;
        self.row(c, half, &mut z, "Frame counter", vec![("Hidden", !i.counter, Instance { counter: false, ..i.clone() }), ("In the title", i.counter, Instance { counter: true, ..i.clone() })]);
        self.row(c, rect(a.x + half.w + 24.0, 0.0, half.w, 0.0), &mut y, "VSync: wait for the monitor", vec![("Off, quicker", !i.vsync, Instance { vsync: false, ..i.clone() }), ("On, no tearing", i.vsync, Instance { vsync: true, ..i.clone() })]);
        self.later(c, a.x, y, run.is_some());
    }

    fn mode(&mut self, c: &Canvas, a: RectF, i: &Instance) -> f32 {
        c.text("Mode", rect(a.x, a.y, 300.0, 22.0), 14.0, true, TEXT, Align::Left);
        let w = (a.w - 8.0) / 2.0;
        for (k, (name, note, desktop)) in [("Phone", "Upright, one app at a time", false), ("Desktop", "Wide, apps in windows", true)].into_iter().enumerate() {
            self.option(c, rect(a.x + k as f32 * (w + 8.0), a.y + 30.0, w, 40.0), name, note, i.desktop == desktop, Instance { desktop, ..i.clone() });
        }
        a.y + 86.0
    }

    fn name_field(&mut self, c: &Canvas, x: f32, y: f32, w: f32) {
        c.text("Name", rect(x, y, 300.0, 22.0), 14.0, true, TEXT, Align::Left);
        let r = rect(x, y + 30.0, w, 40.0);
        c.fill(r, 6.0, WELL);
        c.outline(r, 6.0, BLUE, 1.3);
        let n = if self.name.is_empty() { 0.0 } else { c.text(&self.name, rect(r.x + 14.0, r.y, r.w - 28.0, r.h), 14.5, false, TEXT, Align::Left) };
        c.fill(rect(r.x + 15.0 + n, r.y + 11.0, 1.4, 18.0), 0.0, TEAL);
    }

    fn draw_general(&mut self, c: &Canvas, a: RectF, i: &Instance, run: Option<(u32, bool)>) {
        self.name_field(c, a.x, a.y, 380.0);
        let mut y = self.mode(c, rect(a.x, a.y + 94.0, a.w, 0.0), i);
        if i.light {
            c.text("When its window is closed", rect(a.x, y, 300.0, 22.0), 14.0, true, TEXT, Align::Left);
            y += 30.0;
            for (label, note, keep) in [("Pause it", "Opens again at once, with your apps as they were. It keeps its memory.", true), ("Turn it off", "Gives its memory back to the PC", false)] {
                self.option(c, rect(a.x, y, a.w, 40.0), label, note, i.keep == keep, Instance { keep, ..i.clone() });
                y += 48.0;
            }
            y += 8.0;
        }
        self.later(c, a.x, y, run.is_some());
    }

    fn draw_models(&mut self, c: &Canvas, a: RectF, i: &Instance, run: Option<(u32, bool)>) {
        c.text("Which phone apps see: its name, and in phone mode its screen", rect(a.x, a.y - 4.0, a.w, 22.0), 13.0, false, SOFT, Align::Left);
        let w = (a.w - 20.0) / 3.0;
        for (k, m) in config::MODELS.iter().enumerate() {
            let r = rect(a.x + (k % 3) as f32 * (w + 10.0), a.y + 30.0 + (k / 3) as f32 * 118.0, w, 108.0);
            let to = Instance { model: m.id, ..i.clone() };
            let on = i.model == m.id;
            c.fill(r, 8.0, if on { mix(PANEL, BLUE, 0.35) } else if self.hot(r) { mix(PANEL, BLUE, 0.18) } else { PANEL });
            if on {
                c.outline(r, 8.0, TEAL, 1.4);
            }
            // The phone, in its shape.
            let shape = Instance { desktop: false, ..to.clone() };
            let (pw, ph) = shape.screen().split_once('@').and_then(|s| s.0.split_once('x')).and_then(|(w, h)| Some((w.parse::<f32>().ok()?, h.parse::<f32>().ok()?))).unwrap_or((720.0, 1560.0));
            let p = rect(r.x + 16.0, r.y + 20.0, 68.0 * pw / ph, 68.0);
            c.blend(p, 5.0, mix(BLUE, PANEL, 0.2), mix(TEAL, PANEL, 0.3));
            c.outline(p, 5.0, if on { TEXT } else { DIM }, 1.4);
            let x = r.x + 74.0;
            c.text(m.maker, rect(x, r.y + 17.0, w - 86.0, 20.0), 12.0, false, if on { TEAL } else { DIM }, Align::Left);
            c.text(m.name, rect(x, r.y + 36.0, w - 82.0, 22.0), 14.0, true, TEXT, Align::Left);
            c.text(m.model, rect(x, r.y + 60.0, w - 86.0, 20.0), 12.0, false, SOFT, Align::Left);
            self.spots.push((r, Act::Set(to)));
        }
        self.later(c, a.x, a.y + 30.0 + 3.0 * 118.0 + 2.0, run.is_some());
    }

    /// The strip at the bottom while something isn't saved.
    fn draw_save(&mut self, c: &Canvas) {
        if self.changed().is_none() {
            return;
        }
        let r = rect(MENU, c.h - FOOT - 52.0, c.w - MENU, 52.0);
        // (What it covers can't be clicked.)
        self.spots.retain(|s| s.0.y < r.y || s.0.x < MENU);
        c.fill(r, 0.0, mix(SIDE, BLUE, 0.3));
        c.fill(rect(r.x, r.y, r.w, 1.0), 0.0, BLUE);
        c.fill(rect(r.x + 28.0, r.y + 22.0, 8.0, 8.0), 4.0, AMBER);
        c.text("Changes are not saved yet", rect(r.x + 46.0, r.y, 300.0, r.h), 13.5, true, TEXT, Align::Left);
        let right = r.x + r.w - 28.0;
        self.button(c, rect(right - 110.0, r.y + 10.0, 110.0, 32.0), "Save", BLUE, true, Act::Save);
        self.button(c, rect(right - 230.0, r.y + 10.0, 110.0, 32.0), "Undo", SOFT, false, Act::Undo);
    }

    fn draw_storage(&mut self, c: &Canvas, a: RectF, dir: &Path, run: Option<(u32, bool)>) {
        let p = rect(a.x, a.y, a.w, 118.0);
        c.fill(p, 8.0, PANEL);
        c.text("Apps, accounts and files", rect(p.x + 20.0, p.y + 14.0, 300.0, 20.0), 12.5, false, SOFT, Align::Left);
        let size = match self.sizes.lock().unwrap().get(dir) {
            Some(Some(n)) => bytes(*n),
            _ => "Counting…".into(),
        };
        c.text(&size, rect(p.x + 20.0, p.y + 36.0, 300.0, 36.0), 25.0, true, TEXT, Align::Left);
        c.text(&shown(&dir), rect(p.x + 20.0, p.y + 82.0, p.w - 40.0, 20.0), 12.0, false, DIM, Align::Left);
        let right = p.x + p.w - 20.0;
        self.button(c, rect(right - 120.0, p.y + 20.0, 120.0, 32.0), "Open folder", BLUE, false, Act::OpenFolder(dir.to_path_buf()));
        if dir.join("log.txt").is_file() {
            self.button(c, rect(right - 250.0, p.y + 20.0, 120.0, 32.0), "Open log", BLUE, false, Act::OpenLog);
        }
        let p = rect(a.x, p.y + p.h + 12.0, a.w, 78.0);
        c.fill(p, 8.0, PANEL);
        c.text("Delete this instance", rect(p.x + 20.0, p.y + 16.0, 300.0, 22.0), 14.0, true, TEXT, Align::Left);
        c.text(if run.is_some() { "Stop it first." } else { "Its apps, accounts and files go to the Recycle Bin. Other instances are not touched." }, rect(p.x + 20.0, p.y + 40.0, p.w - 180.0, 20.0), 12.0, false, DIM, Align::Left);
        if run.is_none() {
            self.button(c, rect(p.x + p.w - 120.0, p.y + 23.0, 100.0, 32.0), "Delete", RED, false, Act::Delete);
        }
    }

    fn title(&self, c: &Canvas, a: RectF, title: &str) {
        c.text(title, rect(a.x, a.y, a.w, 36.0), 21.0, true, TEXT, Align::Left);
    }

    fn draw_new(&mut self, c: &Canvas, a: RectF) {
        self.title(c, a, "New instance");
        let i = self.draft.clone();
        let y = a.y + 48.0;
        let w = (a.w - 24.0) / 2.0;
        self.name_field(c, a.x, y, w);
        let _ = self.mode(c, rect(a.x + w + 24.0, y, w, 0.0), &i);
        // (Its kind is for good: the two keep their files differently.)
        let half = (a.w - 8.0) / 2.0;
        for (k, (name, note, light)) in [("Light", "Starts fast, little memory, no sound yet", true), ("Classic", "HyperFluid's own Linux, with sound", false)].into_iter().enumerate() {
            let to = if light == i.light { i.clone() } else { i.clone().of_kind(light, self.classic_ram()) };
            self.option(c, rect(a.x + k as f32 * (half + 8.0), y + 82.0, half, 40.0), name, note, i.light == light, to);
        }
        let y = self.processor(c, rect(a.x, y + 134.0, a.w, 0.0), &i);
        c.text("Graphics card", rect(a.x, y - 4.0, 300.0, 22.0), 14.0, true, TEXT, Align::Left);
        let all: Vec<_> = [Gpu::Auto].into_iter().chain(self.cards.iter().map(|x| Gpu::Card(x.0.clone()))).chain([Gpu::Software]).collect();
        let w = (a.w - 8.0 * (all.len() - 1) as f32) / all.len() as f32;
        for (k, gpu) in all.into_iter().enumerate() {
            self.option(c, rect(a.x + k as f32 * (w + 8.0), y + 24.0, w, 40.0), &gpu_name(&gpu), "", i.gpu == gpu, Instance { gpu, ..i.clone() });
        }
        // (Where an instance's own buttons are.)
        let right = a.x + a.w;
        self.button(c, rect(right - 120.0, a.y + 2.0, 120.0, 32.0), "Create", BLUE, true, Act::Create);
        if self.chosen.is_some() {
            self.button(c, rect(right - 230.0, a.y + 2.0, 100.0, 32.0), "Cancel", BLUE, false, Act::Go(Page::Dashboard));
        }
    }

    fn draw_pc(&mut self, c: &Canvas, a: RectF) {
        self.title(c, a, "This PC");
        let on: u32 = self.list.iter().filter(|s| s.running.is_some()).map(|s| s.i.most_mb()).sum();
        let mut rows = vec![("Processor".to_string(), format!("{} threads", self.threads)), ("Memory".into(), format!("{} GB", self.ram)), ("Given to running instances".into(), if on == 0 { "Nothing is running".into() } else { format!("Up to {}", gb(on)) })];
        rows.extend(self.cards.iter().enumerate().map(|(k, x)| (format!("Graphics card {}", k + 1), gpu_name(&Gpu::Card(x.0.clone())))));
        for (k, (label, value)) in rows.into_iter().enumerate() {
            let r = rect(a.x, a.y + 54.0 + k as f32 * 46.0, a.w, 42.0);
            c.fill(r, 8.0, PANEL);
            c.text(&label, rect(r.x + 20.0, r.y, 220.0, r.h), 13.0, false, SOFT, Align::Left);
            c.text(&value, rect(r.x + 250.0, r.y, r.w - 270.0, r.h), 13.5, true, TEXT, Align::Left);
        }
    }

    fn draw_settings(&mut self, c: &Canvas, a: RectF) {
        self.title(c, a, "Settings");
        let android = self.settings.android.clone();
        let angle = self.settings.angle.clone();
        let image = self.settings.image.clone();
        let version = |d: &Option<PathBuf>| d.as_deref().and_then(config::android_version).map_or(String::new(), |v| v + ". ");
        let near = beside("").is_some_and(|d| config::is_angle(&d));
        let rows = [
            ("Android's image, for light instances", format!("{}Google's, as downloaded. All light instances share it.", version(&image)), image, "Not chosen", Act::PickImage),
            ("Android's files, for classic instances", format!("{}The image, unpacked. All classic instances share them.", version(&android)), android, "Not chosen", Act::PickAndroid),
            ("Graphics files (ANGLE)", "libEGL.dll and libGLESv2.dll. Nothing is drawn without them.".to_string(), angle, if near { "Beside the program" } else { "Not chosen" }, Act::PickAngle),
        ];
        let mut y = a.y + 54.0;
        for (title, note, dir, none, act) in rows {
            let r = rect(a.x, y, a.w, 98.0);
            c.fill(r, 8.0, PANEL);
            let w = r.w - 170.0;
            c.text(title, rect(r.x + 20.0, y + 13.0, w, 22.0), 14.0, true, TEXT, Align::Left);
            c.text(&dir.map_or(none.into(), |d| shown(&d)), rect(r.x + 20.0, y + 38.0, w, 20.0), 13.0, false, SOFT, Align::Left);
            c.text(&note, rect(r.x + 20.0, y + 63.0, w, 20.0), 12.0, false, DIM, Align::Left);
            self.button(c, rect(r.x + r.w - 120.0, y + 33.0, 100.0, 32.0), "Choose", BLUE, false, act);
            y += 110.0;
        }
        c.text(&format!("Instances are kept in {}", shown(&self.home.0)), rect(a.x, y + 4.0, a.w, 20.0), 12.0, false, DIM, Align::Left);
    }
}
