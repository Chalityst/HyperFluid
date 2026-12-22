//! `/dev/fuse`, as far as Android's shared storage needs it.
//!
//! On a device every access to `/storage/emulated` goes from the kernel to
//! the media provider's daemon and back. Here the mount leads straight to
//! the directory the daemon would serve ([`backing`]), without the round
//! trips. The daemon still runs, as Android waits for it: it gets the
//! kernel's greeting, and then no requests until the unmount.
//!
//! So the daemon's own rules (which app sees whose files) don't apply, and
//! a file an app writes by path is in the media library only after a scan.

use crate::waits::{changed, key_of};
use std::cell::RefCell;
use std::rc::Rc;

pub const PATH: &str = "/dev/fuse";
const EPERM: i64 = 1;
const EAGAIN: i64 = 11;
const ENODEV: i64 = 19;
const EINVAL: i64 = 22;

pub type Ref = Rc<RefCell<Fuse>>;

#[derive(Clone, Copy, PartialEq)]
enum State {
    /// Opened, not mounted yet.
    Fresh,
    /// Mounted: the greeting is there to read.
    Greeting,
    Serving,
    Unmounted,
}

/// An open `/dev/fuse`: one connection.
pub struct Fuse {
    state: State,
    pub gen: u64,
}

/// FUSE_INIT: a header (length, opcode, id, node, uid, gid, pid, padding),
/// then the protocol version (7.31), the read-ahead and no features.
fn greeting() -> Vec<u8> {
    let mut b = Vec::new();
    for v in [56u32, 26, 1, 0, 0, 0, 0, 0, 0, 0, 7, 31, 128 << 10, 0] {
        b.extend(v.to_le_bytes());
    }
    b
}

impl Fuse {
    pub fn new() -> Ref {
        Rc::new(RefCell::new(Fuse { state: State::Fresh, gen: 0 }))
    }

    fn become_(&mut self, s: State) {
        self.state = s;
        self.gen += 1;
        changed(key_of(self));
    }

    pub fn mounted(&mut self) -> Result<(), i64> {
        if self.state != State::Fresh {
            return Err(EINVAL);
        }
        self.become_(State::Greeting);
        Ok(())
    }

    pub fn unmounted(&mut self) {
        self.become_(State::Unmounted);
    }

    pub fn readable(&self) -> bool {
        matches!(self.state, State::Greeting | State::Unmounted)
    }

    /// The next request, whole. EAGAIN: none yet.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, i64> {
        match self.state {
            State::Fresh => Err(EPERM),
            State::Serving => Err(EAGAIN),
            State::Unmounted => Err(ENODEV),
            State::Greeting => {
                let g = greeting();
                buf.get_mut(..g.len()).ok_or(EINVAL)?.copy_from_slice(&g);
                self.become_(State::Serving);
                Ok(g.len())
            }
        }
    }

    /// An answer, or a notice to forget something cached (nothing is).
    pub fn write(&mut self, data: &[u8]) -> Result<usize, i64> {
        match self.state {
            State::Fresh => Err(EPERM),
            State::Unmounted => Err(ENODEV),
            _ => Ok(data.len()),
        }
    }
}

/// The directory behind a storage mount at `target`: vold mounts volume
/// `<name>` at `/mnt/user/<user>/<name>`. None for other mounts, which
/// would need their daemon asked (`/mnt/appfuse`).
pub fn backing(target: &str) -> Option<String> {
    let (user, name) = target.strip_prefix("/mnt/user/")?.split_once('/')?;
    if user.parse::<u32>().is_err() || name.is_empty() || name.contains('/') {
        return None;
    }
    Some(if name == "emulated" { "/data/media".into() } else { format!("/mnt/media_rw/{name}") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_from_mount_to_unmount() {
        let f = Fuse::new();
        let mut f = f.borrow_mut();
        let mut b = [0; 8192];
        assert_eq!((f.readable(), f.read(&mut b)), (false, Err(EPERM)));
        f.mounted().unwrap();
        assert_eq!(f.mounted(), Err(EINVAL));
        assert_eq!((f.readable(), f.read(&mut b[..40])), (true, Err(EINVAL)));
        assert_eq!(f.read(&mut b), Ok(56));
        assert_eq!((b[0], b[4], b[8], b[40], b[44]), (56, 26, 1, 7, 31));
        assert_eq!((f.readable(), f.read(&mut b), f.write(&[0; 80])), (false, Err(EAGAIN), Ok(80)));
        f.unmounted();
        assert_eq!((f.readable(), f.read(&mut b), f.write(&[0; 80])), (true, Err(ENODEV), Err(ENODEV)));
    }

    #[test]
    fn volumes_have_a_directory() {
        assert_eq!(backing("/mnt/user/0/emulated").as_deref(), Some("/data/media"));
        assert_eq!(backing("/mnt/user/0/1A2B-3C4D").as_deref(), Some("/mnt/media_rw/1A2B-3C4D"));
        for no in ["/mnt/appfuse/10012_3", "/mnt/user/0", "/mnt/user/x/emulated", "/mnt/user/0/emulated/0"] {
            assert_eq!(backing(no), None);
        }
    }
}
