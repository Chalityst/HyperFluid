//! Files between the PC and the phone.
//!
//! HyperFluid's home app (`shell/`, Pc.java) calls the gateway's port
//! [`PORT`], which only leads here (see [`crate::inet`]). It proves itself
//! with a secret that is new at every start and that Android lets no
//! ordinary app read ([`SECRET`]).
//!
//! After the secret comes what it wants:
//! - `W`: files from the PC, as they are sent: the name's length (2 bytes,
//!   big-endian as all numbers), the name, the size (8), the contents. The
//!   phone answers each with 1 (kept), 0, or for an app 2 (installed)
//!   or 3 (kept, but not installed). An empty name is no file: then
//!   comes the PC's time (8; milliseconds since 1970), after the phone stood
//!   still for a while.
//! - `S`: to give the PC a file: the name as above, then pieces, each with
//!   its length (4), and 0 at the end. The answer is 1 or 0. It goes to
//!   Downloads, HyperFluid, and is marked as one from outside; nothing here
//!   opens it.
//! - `M`: to start again in the other mode (desktop or phone); `P`: to be
//!   turned off. The answer is 1, or 0 if there is no window to do it.

use crate::frame::{folder, say, DOWNLOADS};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Error, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const PORT: u16 = 4010;
/// The secret's file on `/product`, and a label that system apps may read
/// and others may not.
pub const SECRET: (&str, &[u8]) = ("etc/hyperfluid/pc", b"u:object_r:cache_file:s0\0");

static HERE: OnceLock<(SocketAddrV4, String)> = OnceLock::new();
static WAITING: Mutex<Queue> = Mutex::new(Queue { files: VecDeque::new(), clock: false, turn: 0, there: false });
static NEWS: Condvar = Condvar::new();

struct Queue {
    /// Files to send, and how often it was tried.
    files: VecDeque<(PathBuf, u32)>,
    /// The phone's clock is behind.
    clock: bool,
    /// Counts the phone's calls: only the last one is served.
    turn: u64,
    there: bool,
}

#[link(name = "bcrypt")]
unsafe extern "system" {
    fn BCryptGenRandom(alg: *mut std::ffi::c_void, buf: *mut u8, n: u32, flags: u32) -> i32;
}

/// Begin to listen. Gives the secret (none: no transfer this time).
pub fn start() -> Option<&'static str> {
    if let Some(h) = HERE.get() {
        return Some(&h.1);
    }
    let mut b = [0u8; 16];
    // The system's own generator.
    if unsafe { BCryptGenRandom(std::ptr::null_mut(), b.as_mut_ptr(), 16, 2) } != 0 {
        return None;
    }
    let secret: String = b.iter().map(|b| format!("{b:02x}")).collect();
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).ok()?;
    let port = l.local_addr().ok()?.port();
    let _ = HERE.set((SocketAddrV4::new(Ipv4Addr::LOCALHOST, port), secret));
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            std::thread::spawn(move || {
                if let Err(e) = serve(c, &HERE.get().unwrap().1) {
                    if std::env::var_os("HF_NET").is_some() {
                        eprintln!("[share] {e}");
                    }
                }
            });
        }
    });
    HERE.get().map(|h| h.1.as_str())
}

/// Where the guest's calls to [`PORT`] go.
pub fn address() -> Option<SocketAddrV4> {
    HERE.get().map(|h| h.0)
}

/// Tell the phone what time it is: it stood still.
pub fn clock() {
    WAITING.lock().unwrap().clock = true;
    NEWS.notify_all();
}

/// Send these to the phone.
pub fn send(files: Vec<PathBuf>) {
    let (files, others): (Vec<_>, Vec<_>) = files.into_iter().partition(|f| f.is_file());
    if !others.is_empty() {
        say("Folders can't be sent, only files");
    }
    if files.is_empty() {
        return;
    }
    let mut q = WAITING.lock().unwrap();
    q.files.extend(files.into_iter().map(|f| (f, 0)));
    if !q.there {
        say("They are sent when the phone is ready");
    }
    NEWS.notify_all();
}

fn serve(mut c: TcpStream, secret: &str) -> std::io::Result<()> {
    c.set_nodelay(true)?;
    c.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut hello = [0u8; 33];
    c.read_exact(&mut hello)?;
    let wrong = hello.iter().zip(secret.bytes()).fold(0, |d, (a, b)| d | (a ^ b));
    if wrong != 0 {
        return Err(Error::other("a call without the secret"));
    }
    match hello[32] {
        b'W' => give(c),
        b'S' => {
            c.set_read_timeout(Some(Duration::from_secs(60)))?;
            let dir = folder(&DOWNLOADS).ok_or(ErrorKind::NotFound)?.join("HyperFluid");
            take(c, &dir)
        }
        b'M' | b'P' => {
            let done = crate::frame::end(hello[32] == b'M');
            c.write_all(&[done as u8])
        }
        _ => Err(Error::other("an unknown wish")),
    }
}

fn give(mut c: TcpStream) -> std::io::Result<()> {
    // (An answer may take the time of a slow disk.)
    c.set_read_timeout(Some(Duration::from_secs(120)))?;
    let turn = {
        let mut q = WAITING.lock().unwrap();
        q.turn += 1;
        q.there = true;
        NEWS.notify_all();
        q.turn
    };
    loop {
        let (file, tries) = {
            let mut q = WAITING.lock().unwrap();
            loop {
                if q.turn != turn {
                    return Ok(());
                }
                if std::mem::take(&mut q.clock) {
                    drop(q);
                    if let Err(e) = put_clock(&mut c) {
                        // (Then to its next call.)
                        WAITING.lock().unwrap().clock = true;
                        return Err(e);
                    }
                    q = WAITING.lock().unwrap();
                    continue;
                }
                if let Some(f) = q.files.pop_front() {
                    break f;
                }
                q = NEWS.wait(q).unwrap();
            }
        };
        let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let source = File::open(&file).and_then(|f| Ok((f.metadata()?.len(), f)));
        let Ok((size, f)) = source else {
            say(format!("{name} can't be read"));
            continue;
        };
        match put(&mut c, &name, size, f) {
            Ok(1) => say(format!("Sent {name}")),
            Ok(2) => say(format!("Installed {name}")),
            Ok(3) => say(format!("{name} could not be installed")),
            Ok(_) => say(format!("The phone could not keep {name}")),
            Err(e) => {
                // The phone is gone, or calls again: once more then.
                let mut q = WAITING.lock().unwrap();
                if tries < 2 {
                    q.files.push_front((file, tries + 1));
                } else {
                    say(format!("{name} could not be sent"));
                }
                q.there &= q.turn != turn;
                return Err(e);
            }
        }
    }
}

/// Tells how far a file is, now and then.
struct Progress(String, Instant);

impl Progress {
    fn tell(&mut self, done: u64, size: Option<u64>) {
        if self.1.elapsed() > Duration::from_millis(400) {
            self.1 = Instant::now();
            say(match size {
                Some(n) => format!("{}: {}%", self.0, done * 100 / n.max(1)),
                None => format!("{}: {} MB", self.0, done >> 20),
            });
        }
    }
}

fn put_clock(c: &mut TcpStream) -> std::io::Result<()> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    c.write_all(&[[0; 2].as_slice(), &now.to_be_bytes()].concat())?;
    // (A line that broke meanwhile is known soon.)
    c.set_read_timeout(Some(Duration::from_secs(5)))?;
    c.read_exact(&mut [0])?;
    c.set_read_timeout(Some(Duration::from_secs(120)))
}

fn put(c: &mut TcpStream, name: &str, size: u64, mut from: impl Read) -> std::io::Result<u8> {
    let short: String = name.chars().take(200).collect();
    c.write_all(&(short.len() as u16).to_be_bytes())?;
    c.write_all(short.as_bytes())?;
    c.write_all(&size.to_be_bytes())?;
    let mut told = Progress(format!("Sending {name}"), Instant::now());
    let mut b = vec![0u8; 1 << 18];
    let mut left = size;
    while left > 0 {
        let most = b.len().min(left as usize);
        let n = from.read(&mut b[..most])?;
        if n == 0 {
            return Err(ErrorKind::UnexpectedEof.into()); // it got shorter
        }
        c.write_all(&b[..n])?;
        left -= n as u64;
        told.tell(size - left, Some(size));
    }
    if is_app(name) {
        say(format!("Installing {name}"));
        // (A big one takes its time.)
        c.set_read_timeout(Some(Duration::from_secs(400)))?;
    }
    let mut answer = [0];
    c.read_exact(&mut answer)?;
    c.set_read_timeout(Some(Duration::from_secs(120)))?;
    Ok(answer[0])
}

/// (The phone knows them by the same endings: Install.java.)
fn is_app(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [".apk", ".apks", ".xapk", ".apkm"].iter().any(|e| name.ends_with(e))
}

fn take(mut c: TcpStream, dir: &Path) -> std::io::Result<()> {
    let mut n = [0u8; 2];
    c.read_exact(&mut n)?;
    let mut name = vec![0u8; (u16::from_be_bytes(n) as usize).min(1024)];
    c.read_exact(&mut name)?;
    let name = safe(&String::from_utf8_lossy(&name));
    std::fs::create_dir_all(dir)?;
    let (path, mut f) = fresh(dir, &name)?;
    let got = pieces(&mut c, &mut f, &name);
    drop(f);
    if got.is_err() {
        // (Ours, made a moment ago, and not whole.)
        let _ = std::fs::remove_file(&path);
        say(format!("{name} did not arrive whole"));
        let _ = c.write_all(&[0]);
        return got;
    }
    // Windows then asks before it opens a program, as after a download.
    let mut mark = path.clone().into_os_string();
    mark.push(":Zone.Identifier");
    let _ = std::fs::write(mark, "[ZoneTransfer]\r\nZoneId=3\r\n");
    say(format!("Saved {name} in Downloads, HyperFluid"));
    c.write_all(&[1])
}

fn pieces(c: &mut TcpStream, f: &mut File, name: &str) -> std::io::Result<()> {
    let mut told = Progress(format!("Getting {name}"), Instant::now());
    let mut b = vec![0u8; 1 << 18];
    let mut done = 0;
    loop {
        let mut n = [0u8; 4];
        c.read_exact(&mut n)?;
        let mut left = u32::from_be_bytes(n) as usize;
        if left == 0 {
            return Ok(());
        }
        while left > 0 {
            let most = left.min(b.len());
            c.read_exact(&mut b[..most])?;
            f.write_all(&b[..most])?;
            left -= most;
            done += most as u64;
            told.tell(done, None);
        }
    }
}

/// A new file of this name, or with a number if there is one.
fn fresh(dir: &Path, name: &str) -> std::io::Result<(PathBuf, File)> {
    let (stem, end) = match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    };
    for i in 1..10000 {
        let path = dir.join(if i == 1 { name.to_string() } else { format!("{stem} ({i}){end}") });
        match File::create_new(&path) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            r => return r.map(|f| (path, f)),
        }
    }
    Err(ErrorKind::AlreadyExists.into())
}

/// A name that is only a name, and one Windows takes.
fn safe(name: &str) -> String {
    let s: String = name.chars().map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect();
    let mut s: String = s.trim().trim_end_matches(['.', ' ']).to_string();
    if s.chars().count() > 120 {
        // (The end says what it is.)
        let end: String = s.rfind('.').map(|i| s[i..].chars().take(12).collect()).unwrap_or_default();
        s = s.chars().take(120).collect::<String>() + &end;
    }
    let stem = s.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || (stem.chars().count() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && !stem.ends_with(|c: char| c.is_ascii_alphabetic()));
    match s.as_str() {
        "" => "File".into(),
        _ if device => format!("_{s}"),
        _ => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_only_names() {
        for (from, to) in [("a.txt", "a.txt"), ("..\\..\\x.exe", ".._.._x.exe"), ("/etc/passwd", "_etc_passwd"), ("nul.txt", "_nul.txt"), ("COM1", "_COM1"), ("comb", "comb"), ("a:b", "a_b"), ("..", "File"), ("x. .", "x"), ("กข.png", "กข.png")] {
            assert_eq!(safe(from), to);
        }
        let long = safe(&("n".repeat(400) + ".jpeg"));
        assert!(long.len() < 140 && long.ends_with(".jpeg"));
    }

    #[test]
    fn files_go_both_ways() {
        let secret = start().unwrap();
        let to = address().unwrap();
        // Without the secret nothing happens.
        let mut c = TcpStream::connect(to).unwrap();
        c.write_all(&[b'0'; 33]).unwrap();
        assert!(matches!(c.read(&mut [0; 1]), Ok(0) | Err(_)));
        // To the phone.
        let dir = std::env::temp_dir().join(format!("hf-share-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("one.bin");
        std::fs::write(&file, [7u8; 300_000]).unwrap();
        let mut c = TcpStream::connect(to).unwrap();
        c.write_all(format!("{secret}W").as_bytes()).unwrap();
        send(vec![file]);
        let mut head = [0u8; 2 + 7 + 8];
        c.read_exact(&mut head).unwrap();
        assert_eq!(&head[..9], b"\0\x07one.bin");
        let mut b = vec![0; u64::from_be_bytes(head[9..].try_into().unwrap()) as usize];
        c.read_exact(&mut b).unwrap();
        c.write_all(&[1]).unwrap();
        assert!(b == [7u8; 300_000]);
        // From the phone, twice the same name; the third breaks off.
        for (i, whole) in [true, true, false].into_iter().enumerate() {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            let there = l.accept().unwrap().0;
            c.write_all(b"\0\x05b.txt\0\0\0\x02hi").unwrap();
            if whole {
                c.write_all(&[0; 4]).unwrap();
            } else {
                c.shutdown(std::net::Shutdown::Write).unwrap();
            }
            assert_eq!(take(there, &dir).is_ok(), whole);
            let mut a = [9];
            c.read_exact(&mut a).unwrap();
            assert_eq!(a[0], whole as u8, "{i}");
        }
        assert_eq!(std::fs::read(dir.join("b.txt")).unwrap(), b"hi");
        assert!(dir.join("b (2).txt").exists() && !dir.join("b (3).txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
