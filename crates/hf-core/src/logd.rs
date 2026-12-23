//! A minimal Android log daemon: liblog's writer socket.
//!
//! Android programs log by sending datagrams to `/dev/socket/logdw` (one
//! packet per message: a header with the log buffer id, thread id and time,
//! then priority, tag and text). HyperFluid accepts that socket itself and
//! prints the messages to stderr like `logcat` would: warnings and worse
//! always, everything when `HF_LOGCAT` is set in the host environment.

use std::cell::RefCell;
use std::rc::Rc;

use crate::ipc::{Listener, Registry, Sock, SOCK_DGRAM};

pub const SOCKET_PATH: &str = "/dev/socket/logdw";

/// Binary (event) logs: not text.
const BINARY_BUFFERS: [u8; 3] = [2, 5, 6]; // events, stats, security
const WARN: u8 = 5;

pub struct Logd {
    listener: Rc<RefCell<Listener>>,
    conns: Vec<Sock>,
    verbose: bool,
    /// Lines printed so far (for tests).
    pub lines: Vec<String>,
}

pub type LogdRef = Rc<RefCell<Logd>>;

impl Logd {
    pub fn start(reg: &Registry) -> LogdRef {
        let listener = Listener::new(SOCK_DGRAM, SOCKET_PATH);
        reg.borrow_mut().insert(SOCKET_PATH.into(), Rc::downgrade(&listener));
        let verbose = std::env::var_os("HF_LOGCAT").is_some();
        Rc::new(RefCell::new(Logd { listener, conns: Vec::new(), verbose, lines: Vec::new() }))
    }

    /// Take new connections and print what arrived.
    pub fn serve(&mut self) {
        let listening = Sock::Listening(self.listener.clone());
        while let Ok(s) = listening.accept(true) {
            self.conns.push(s);
        }
        let mut buf = vec![0u8; 5 * 1024];
        let mut i = 0;
        while i < self.conns.len() {
            let mut closed = false;
            loop {
                match self.conns[i].read(&mut buf, true) {
                    Ok(0) => {
                        closed = true;
                        break;
                    }
                    Ok(n) => {
                        if let Some(line) = format(&buf[..n]) {
                            if line.1 >= WARN || self.verbose {
                                print(format!("{}\n", line.0));
                            }
                            self.lines.push(line.0);
                        }
                    }
                    Err(_) => break,
                }
            }
            if closed {
                self.conns.remove(i);
            } else {
                i += 1;
            }
        }
    }
}

/// Print a packet a guest sends to Android's own log daemon (when `init`
/// runs the real `logd`): warnings and worse, or everything with
/// `HF_LOGCAT=1`, as HyperFluid's own daemon does.
pub fn echo(p: &[u8]) {
    if let Some((line, prio)) = format(p) {
        if prio >= WARN || std::env::var_os("HF_LOGCAT").is_some() {
            print(line + "\n");
        }
    }
}

/// Print `text` to stderr from a thread of its own: Android logs hundreds of
/// lines a second, and each write to a file or console can take the time of
/// many system calls. [`flush`] waits until all of it is out.
pub fn print(text: String) {
    if writer().send(Some(text)).is_err() {
        eprintln!("[hf] the log's writer is gone");
    }
}

/// Wait until everything given to [`print`] so far is written.
pub fn flush() {
    if WRITER.get().is_some() && writer().send(None).is_ok() {
        let _ = DONE.lock().map(|r| r.as_ref().map(|r| r.recv()));
    }
}

type Line = Option<String>;
static WRITER: std::sync::OnceLock<std::sync::mpsc::SyncSender<Line>> = std::sync::OnceLock::new();
static DONE: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>> = std::sync::Mutex::new(None);

fn writer() -> &'static std::sync::mpsc::SyncSender<Line> {
    WRITER.get_or_init(|| {
        // (Bounded: a stopped console holds the guest up, not memory.)
        let (tx, rx) = std::sync::mpsc::sync_channel::<Line>(4096);
        let (done, wait) = std::sync::mpsc::channel();
        *DONE.lock().unwrap() = Some(wait);
        std::thread::spawn(move || write_lines(&rx, &mut std::io::stderr(), &done));
        tx
    })
}

/// Write what comes, as much at once as there is; None asks for a word when
/// all before it is written.
fn write_lines(rx: &std::sync::mpsc::Receiver<Line>, out: &mut dyn std::io::Write, done: &std::sync::mpsc::Sender<()>) {
    while let Ok(first) = rx.recv() {
        let mut text = String::new();
        let mut asked = 0;
        for l in std::iter::once(first).chain(rx.try_iter().take(512)) {
            match l {
                Some(l) => text += &l,
                None => asked += 1,
            }
        }
        let _ = out.write_all(text.as_bytes());
        for _ in 0..asked {
            let _ = done.send(());
        }
    }
}

/// Decode one packet: (logcat-style line, priority).
fn format(p: &[u8]) -> Option<(String, u8)> {
    // android_log_header_t: id (u8), tid (u16), realtime (2 x u32), packed.
    let (id, tid) = (*p.first()?, u16::from_le_bytes([*p.get(1)?, *p.get(2)?]));
    if BINARY_BUFFERS.contains(&id) {
        return None;
    }
    let body = p.get(11..)?;
    let prio = *body.first()?;
    let rest = &body[1..];
    let tag_end = rest.iter().position(|&c| c == 0)?;
    let tag = String::from_utf8_lossy(&rest[..tag_end]);
    let msg = String::from_utf8_lossy(&rest[tag_end + 1..]);
    let msg = msg.trim_end_matches(['\0', '\n']);
    let level = match prio {
        2 => 'V',
        3 => 'D',
        4 => 'I',
        5 => 'W',
        6 => 'E',
        7 => 'F',
        _ => '?',
    };
    Some((format!("{level}/{tag}({tid}): {msg}"), prio))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn lines_are_written_in_order_before_the_answer() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (done, wait) = std::sync::mpsc::channel();
        for i in 0..2000 {
            tx.send(Some(format!("{i}\n"))).unwrap();
        }
        tx.send(None).unwrap();
        drop(tx);
        let mut out = Vec::new();
        write_lines(&rx, &mut out, &done);
        assert_eq!(wait.try_iter().count(), 1);
        assert_eq!(String::from_utf8(out).unwrap(), (0..2000).map(|i| format!("{i}\n")).collect::<String>());
    }

    #[test]
    fn prints_liblog_packets() {
        let reg: Registry = Rc::new(RefCell::new(HashMap::new()));
        let logd = Logd::start(&reg);
        let mut c = Sock::Fresh { stype: SOCK_DGRAM, name: None };
        c.connect(&reg, SOCKET_PATH, [9, 0, 0]).unwrap();
        // Header: main buffer, tid 1234, time; then priority, tag, text.
        let mut p = vec![0u8];
        p.extend(1234u16.to_le_bytes());
        p.extend([0u8; 8]);
        p.push(4);
        p.extend(b"hf\0hello\n\0");
        c.write(&p, true).unwrap();
        let mut ev = vec![2u8]; // an event log: binary, not printed
        ev.extend([0u8; 14]);
        c.write(&ev, true).unwrap();
        logd.borrow_mut().serve();
        assert_eq!(logd.borrow().lines, ["I/hf(1234): hello"]);
    }
}
