//! Vulkan for Android's apps. The driver in Google's image (`vulkan.ranchu`,
//! Mesa's gfxstream) sends every call through its graphics pipe; here each is
//! unpacked ([`wire`], [`table`]), run on the PC's own Vulkan, and answered.
//!
//! - An app gets numbers for its objects, never the PC's addresses: a number
//!   it was not given is refused.
//! - Each pipe that speaks Vulkan has a thread of its own, since calls may
//!   wait for each other. The driver numbers an app's calls, and they are
//!   run in that order whichever pipe they come from.
//! - Memory that apps write is ordinary memory of this program, given both
//!   to the graphics card and to the guest.
//! - What an app shows is copied into the screen's own buffer ([`posts`]).

pub mod table;
pub mod wire;

#[cfg(windows)]
mod host;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::{mpsc, Arc, Mutex, OnceLock, Weak};

/// What the driver is told that this can do.
pub const FEATURES: &str = "ANDROID_EMU_vulkan ANDROID_EMU_deferred_vulkan_commands ANDROID_EMU_vulkan_create_resources_with_requirements \
ANDROID_EMU_vulkan_free_memory_sync ANDROID_EMU_vulkan_async_queue_submit ANDROID_EMU_vulkan_queue_submit_with_commands ANDROID_EMU_direct_mem ";

/// Vulkan's calls have these numbers, and those above.
pub const FIRST: u32 = 20000;

/// Is it asked for (`HF_VULKAN=1`), and does this PC have it?
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("HF_VULKAN").is_ok_and(|v| v == "1") && available())
}

#[cfg(windows)]
fn available() -> bool {
    host::library().is_some()
}

#[cfg(not(windows))]
fn available() -> bool {
    false
}

/// The guest's memory where apps see what they share with the graphics
/// card: its address there and here, and how to change what is behind it.
pub struct Area {
    pub mapper: crate::whp::Mapper,
    pub gpa: u64,
    pub host: usize,
    pub size: u64,
}

pub static AREA: OnceLock<Area> = OnceLock::new();

/// A picture an app has finished: color buffer, size, rows of 4-byte RGBA.
pub struct Post {
    pub buffer: u32,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

static POSTS: Mutex<VecDeque<Post>> = Mutex::new(VecDeque::new());

/// The pictures finished since the last question. They must be in place
/// before anything that the guest sends later.
pub fn posts() -> VecDeque<Post> {
    std::mem::take(&mut POSTS.lock().unwrap())
}

/// One app's Vulkan, whichever pipes it uses.
struct Process {
    /// The last call that was run.
    turn: AtomicU32,
    /// The app has ended.
    ended: AtomicBool,
    #[cfg(windows)]
    objects: host::Objects,
}

/// Keeps an app's objects for as long as the app runs: its threads, and
/// their pipes with them, come and go.
pub struct App(Option<Arc<Process>>);

impl App {
    pub fn new(id: u64) -> App {
        App(Some(process(id)))
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            p.ended.store(true, SeqCst);
            // (To end what it left may take a while.)
            let _ = std::thread::Builder::new().name("vulkan end".into()).spawn(move || drop(p));
        }
    }
}

/// The apps, by the number that each got at its start.
static PROCESSES: Mutex<Option<HashMap<u64, Weak<Process>>>> = Mutex::new(None);

fn process(id: u64) -> Arc<Process> {
    let mut all = PROCESSES.lock().unwrap();
    let all = all.get_or_insert_with(HashMap::new);
    if let Some(p) = all.get(&id).and_then(Weak::upgrade) {
        return p;
    }
    all.retain(|_, p| p.strong_count() > 0);
    let p = Arc::new(Process {
        turn: AtomicU32::new(0),
        ended: AtomicBool::new(false),
        #[cfg(windows)]
        objects: Default::default(),
    });
    all.insert(id, Arc::downgrade(&p));
    p
}

/// Where a pipe's answers go.
pub type Answer = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

/// A pipe that speaks Vulkan.
pub struct Client {
    calls: mpsc::Sender<Vec<u8>>,
    gone: Arc<AtomicBool>,
}

impl Client {
    pub fn new(process_id: u64, answer: Answer) -> Client {
        let (calls, rx) = mpsc::channel::<Vec<u8>>();
        let gone = Arc::new(AtomicBool::new(false));
        let (g, p) = (gone.clone(), process(process_id));
        std::thread::Builder::new()
            .name("vulkan".into())
            .stack_size(4 << 20)
            .spawn(move || {
                while let Ok(call) = rx.recv() {
                    // (What a thread sent last counts too, though it has
                    // ended: others wait for their turn after it.)
                    if p.ended.load(SeqCst) {
                        break;
                    }
                    if let Err(e) = serve(&p, &call, &answer, &g) {
                        // (What comes after it would be read wrongly: the
                        // app sees a device that is lost, nobody else does.)
                        eprintln!("[vulkan] an app's call is refused: {e}");
                        p.turn.fetch_add(1, SeqCst);
                    }
                }
            })
            .expect("a thread");
        Client { calls, gone }
    }

    /// One whole call, with its number and length.
    pub fn send(&self, call: Vec<u8>) {
        let _ = self.calls.send(call);
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.gone.store(true, SeqCst);
    }
}

/// Run one call when it is its turn.
fn serve(p: &Arc<Process>, call: &[u8], answer: &Answer, gone: &AtomicBool) -> Result<(), String> {
    let mut r = wire::Reader { b: call, at: 0 };
    let (op, _) = (r.u32()?, r.u32()?);
    let number = r.u32()?;
    let mut tries = 0u32;
    while number.wrapping_sub(p.turn.load(SeqCst)) != 1 {
        if p.ended.load(SeqCst) || tries > 60_000 && gone.load(SeqCst) {
            return Ok(());
        }
        tries += 1;
        match tries {
            0..=200 => std::hint::spin_loop(),
            201..=1000 => std::thread::yield_now(),
            _ => std::thread::sleep(std::time::Duration::from_micros(200)),
        }
        if tries == 30_000 {
            eprintln!("[vulkan] call {op} is number {number}, but the last one was {}", p.turn.load(SeqCst));
        }
    }
    #[cfg(windows)]
    {
        let next = || {
            p.turn.fetch_add(1, SeqCst);
        };
        p.objects.run(op, &mut r, answer, &next)
    }
    #[cfg(not(windows))]
    {
        let _ = answer;
        Err(format!("no Vulkan here for {op}"))
    }
}
