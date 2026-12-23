//! Compiled shaders, kept between runs.
//!
//! Compiling and linking Android's shaders takes seconds of every boot and
//! part of every app's start. ANGLE can hand the results to its user and ask
//! for them again (`EGL_ANDROID_blob_cache`): they go in one file in the
//! phone's own folder. ANGLE's keys cover the source, its own version and the
//! graphics card, and it checks what it gets back.
//!
//! The file is a sequence of records: magic, key length, value length, a
//! checksum of both, key, value. What follows a damaged record is dropped.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

/// The file's name in the phone's folder (hidden from the guest).
pub const NAME: &str = ".hfshaders";

const MAGIC: u32 = 0x3153_4648; // "HFS1"
const HEADER: usize = 20;
/// Past this size the file is started anew.
const MAX: u64 = 64 << 20;

#[derive(Default)]
pub struct Cache {
    map: HashMap<Vec<u8>, Vec<u8>>,
    /// Open for adding records (None: another run has it, or it failed).
    file: Option<File>,
    size: u64,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

/// Use the cache in folder `dir`, unless one is in use: Android's init runs
/// itself again several times, and each comes by here. `HF_SHADER_CACHE=0`:
/// none.
pub fn start(dir: &Path) {
    if std::env::var("HF_SHADER_CACHE").as_deref() != Ok("0") {
        CACHE.lock().unwrap().get_or_insert_with(|| Cache::load(&dir.join(NAME)));
    }
}

/// Is there a cache?
pub fn active() -> bool {
    CACHE.lock().unwrap().is_some()
}

/// Do `f` with the cache, if there is one (ANGLE may ask on any thread).
pub fn with<T>(f: impl FnOnce(&mut Cache) -> T) -> Option<T> {
    CACHE.lock().ok()?.as_mut().map(f)
}

fn checksum(key: &[u8], value: &[u8]) -> u64 {
    // FNV-1a.
    key.iter().chain(value).fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

fn record(key: &[u8], value: &[u8]) -> Vec<u8> {
    let mut r = Vec::with_capacity(HEADER + key.len() + value.len());
    r.extend(MAGIC.to_le_bytes());
    r.extend((key.len() as u32).to_le_bytes());
    r.extend((value.len() as u32).to_le_bytes());
    r.extend(checksum(key, value).to_le_bytes());
    r.extend(key);
    r.extend(value);
    r
}

/// The complete records in `b`, and where they end.
fn records(b: &[u8]) -> (HashMap<Vec<u8>, Vec<u8>>, usize) {
    let mut map = HashMap::new();
    let mut at = 0;
    while let Some(h) = b.get(at..at + HEADER) {
        let u = |k: usize| u32::from_le_bytes(h[k..k + 4].try_into().unwrap());
        let (k, v) = (u(4) as usize, u(8) as usize);
        let sum = u64::from_le_bytes(h[12..20].try_into().unwrap());
        let Some(body) = b.get(at + HEADER..at + HEADER + k + v) else { break };
        let (key, value) = body.split_at(k);
        if u(0) != MAGIC || checksum(key, value) != sum {
            break;
        }
        map.insert(key.to_vec(), value.to_vec());
        at += HEADER + k + v;
    }
    (map, at)
}

impl Cache {
    pub fn load(path: &Path) -> Cache {
        let mut o = OpenOptions::new();
        o.read(true).write(true).create(true).truncate(false);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            o.share_mode(1); // others may read
        }
        let mut file = o.open(path).ok();
        let mut data = Vec::new();
        match file.as_mut() {
            Some(f) => {
                let _ = f.read_to_end(&mut data);
            }
            None => data = read_shared(path),
        }
        let (mut map, mut end) = records(&data);
        if end as u64 > MAX {
            (map, end) = (HashMap::new(), 0);
        }
        if let Some(f) = file.as_mut() {
            if (end < data.len() && f.set_len(end as u64).is_err()) || f.seek(SeekFrom::Start(end as u64)).is_err() {
                file = None;
            }
        }
        Cache { map, file, size: end as u64 }
    }

    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        self.map.get(key).map(Vec::as_slice)
    }

    pub fn set(&mut self, key: &[u8], value: &[u8]) {
        if self.get(key) == Some(value) {
            return;
        }
        let r = record(key, value);
        if self.size + r.len() as u64 <= MAX {
            if let Some(f) = self.file.as_mut() {
                match f.write_all(&r) {
                    Ok(()) => self.size += r.len() as u64,
                    // (A cut record is dropped next time.)
                    Err(_) => self.file = None,
                }
            }
        }
        self.map.insert(key.to_vec(), value.to_vec());
    }
}

/// What a file another run has open for writing holds so far.
fn read_shared(path: &Path) -> Vec<u8> {
    let mut o = OpenOptions::new();
    o.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        o.share_mode(3);
    }
    let mut b = Vec::new();
    if let Ok(mut f) = o.open(path) {
        let _ = f.read_to_end(&mut b);
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_values_and_drops_damage() {
        let path = std::env::temp_dir().join(format!("hfshaders-test-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let mut c = Cache::load(&path);
            assert_eq!(c.get(b"a"), None);
            c.set(b"a", b"one");
            c.set(b"b", &[7; 5000]);
            c.set(b"a", b"two");
        }
        let len = {
            let c = Cache::load(&path);
            assert_eq!((c.get(b"a"), c.get(b"b")), (Some(&b"two"[..]), Some(&[7; 5000][..])));
            std::fs::metadata(&path).unwrap().len()
        };
        // Cut short: the last record goes, and new ones follow the rest.
        OpenOptions::new().write(true).open(&path).unwrap().set_len(len - 1).unwrap();
        {
            let mut c = Cache::load(&path);
            assert_eq!(c.get(b"a"), Some(&b"one"[..]));
            c.set(b"c", b"three");
        }
        // A changed byte: that record and what follows it go.
        let mut all = std::fs::read(&path).unwrap();
        assert_eq!(records(&all).0.len(), 3);
        all[HEADER + 1] ^= 1;
        assert_eq!(records(&all), (HashMap::new(), 0));
        let _ = std::fs::remove_file(&path);
    }
}
