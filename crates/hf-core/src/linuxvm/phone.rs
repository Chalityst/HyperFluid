//! A phone's own disks, in a folder (`hf linux --image <Google's image>
//! --phone <folder>`): made empty when missing, and taking only the room on
//! the PC that Android has written to.
//!
//! Android doesn't format its data disk itself. `blank.bin` is what Google's
//! `mke2fs` wrote on one of 16 GB (with the features `/data` needs): the few
//! blocks that aren't zeros.

use super::Args;
use std::fs::File;
use std::io::{self, Error, ErrorKind, Write};
use std::os::windows::fs::FileExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

static BLANK: &[u8] = include_bytes!("blank.bin");
const BLOCK: usize = 4096;

#[link(name = "kernel32")]
extern "system" {
    fn DeviceIoControl(file: *mut std::ffi::c_void, code: u32, input: *const std::ffi::c_void, n: u32, out: *mut std::ffi::c_void, room: u32, got: *mut u32, overlapped: *mut std::ffi::c_void) -> i32;
}

fn control(f: &File, code: u32, input: &[u64]) -> io::Result<()> {
    let mut got = 0;
    // SAFETY: Windows only reads `input`, which has this size.
    let ok = unsafe { DeviceIoControl(f.as_raw_handle().cast(), code, input.as_ptr().cast(), size_of_val(input) as u32, std::ptr::null_mut(), 0, &mut got, std::ptr::null_mut()) };
    if ok == 0 { Err(Error::last_os_error()) } else { Ok(()) }
}

/// Let zeros take no room (FSCTL_SET_SPARSE).
fn sparse(f: &File) -> io::Result<()> {
    control(f, 0x9_00c4, &[])
}

/// Make a part zeros, giving back its room (FSCTL_SET_ZERO_DATA).
pub fn zero(f: &File, at: u64, len: u64) -> io::Result<()> {
    control(f, 0x9_80c8, &[at, at + len])
}

/// The blocks of an empty data disk (place in the file, contents), and its size.
fn blank() -> Option<(u64, Vec<(u64, Vec<u8>)>)> {
    let (size, b) = BLANK.split_first_chunk::<8>()?;
    let u16_at = |at: usize| Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?));
    let (kinds, places) = (u16_at(0)? as usize, u16_at(2)? as usize);
    let mut at = 4 + places * 6;
    let mut contents = Vec::new();
    for _ in 0..kinds {
        // Runs of words: the same one again and again, or different ones.
        let mut p = Vec::with_capacity(BLOCK);
        while p.len() < BLOCK {
            let n = u16_at(at)?;
            at += 2;
            let len = if n >> 15 == 1 { 4 } else { n as usize * 4 };
            let words = b.get(at..at + len)?;
            (0..if n >> 15 == 1 { n & 0x7fff } else { 1 }).for_each(|_| p.extend(words));
            at += len;
        }
        contents.push(p);
    }
    let all = (0..places).map(|k| {
        let at = 4 + k * 6;
        let block = u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?);
        Some((block as u64 * BLOCK as u64, contents.get(u16_at(at + 4)? as usize)?.clone()))
    });
    Some((u64::from_le_bytes(*size), all.collect::<Option<_>>()?))
}

/// Make a disk that isn't there yet, whole or not at all.
fn make(path: &Path, fill: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    if path.exists() {
        return Ok(());
    }
    let new = path.with_extension("new");
    let mut f = File::create(&new)?;
    fill(&mut f)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(new, path)
}

fn disks(image: &Path, dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    // (Its first contents are Google's, so that Android need not restart.)
    make(&dir.join("metadata.img"), |f| f.write_all(&std::fs::read(image.join("encryptionkey.img"))?))?;
    make(&dir.join("cache.img"), |f| sparse(f).and_then(|_| f.set_len(16 << 20)))?;
    make(&dir.join("data.img"), |f| {
        let (size, blocks) = blank().ok_or(ErrorKind::InvalidData)?;
        sparse(f)?;
        f.set_len(size)?;
        blocks.iter().try_for_each(|(at, b)| if f.seek_write(b, *at)? == b.len() { Ok(()) } else { Err(ErrorKind::WriteZero.into()) })
    })
}

/// Android's settings for its start. `boot`: the image's own, which say what
/// its `vbmeta` is (`param: "androidboot.x=y"`).
fn settings(boot: &str, dir: &Path) -> String {
    let own = boot.lines().filter_map(|l| l.trim().strip_prefix("param: \"")?.strip_suffix('"')?.split_once('='));
    // Each phone has a serial number, the same one every time.
    let serial = dir.to_string_lossy().bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3));
    let serial = format!("HF{:010X}", serial >> 24);
    let mut t = String::from("androidboot.boot_devices=\"pci0000:00/0000:00:03.0\",\"pci0000:00/0000:00:06.0\"\n");
    let rate = crate::device::rate().to_string();
    let ours = [("qemu.vsync", rate.as_str()), ("hardware", "ranchu"), ("verifiedbootstate", "orange"), ("serialno", &serial), ("qemu", "1"), ("dalvik.vm.heapsize", "256m"), ("opengles.version", "196609"), ("hardwareegl", "emulation")];
    ours.iter().for_each(|(k, v)| t += &format!("androidboot.{k}=\"{v}\"\n"));
    if crate::vk::on() {
        t += "androidboot.hardware.vulkan=\"ranchu\"\n";
    }
    own.for_each(|(k, v)| t += &format!("{k}=\"{v}\"\n"));
    t
}

/// Fill in what a phone is started with.
pub fn set_up(a: &mut Args, image: &Path, dir: &Path) -> Result<(), String> {
    let of = |name: &str| image.join(name).to_string_lossy().into_owned();
    if let Some(gone) = ["kernel-ranchu", "ramdisk.img", "system.img", "encryptionkey.img"].iter().find(|f| !image.join(f).is_file()) {
        return Err(format!("{}: no {gone} there", image.display()));
    }
    disks(image, dir).map_err(|e| format!("{}: its disks could not be made: {e}", dir.display()))?;
    let dir = std::fs::canonicalize(dir).map_err(|e| e.to_string())?;
    (a.kernel, a.initrd) = (of("kernel-ranchu"), Some(of("ramdisk.img")));
    a.settings = settings(&std::fs::read_to_string(of("VerifiedBootParams.textproto")).unwrap_or_default(), &dir);
    a.disks.push((3, of("system.img"), true));
    for (slot, name) in [(4, "cache.img"), (5, "data.img"), (6, "metadata.img")] {
        a.disks.push((slot, dir.join(name).to_string_lossy().into_owned(), false));
    }
    // (With SysRq Linux can be told to write everything down at the end.)
    a.append = format!("loglevel=4 sysrq_always_enabled {}", a.append);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn an_empty_disk() {
        let (size, blocks) = blank().unwrap();
        assert_eq!(size, 16 << 30);
        assert!(blocks.iter().all(|(at, b)| b.len() == BLOCK && at + BLOCK as u64 <= size));
        // The superblock: 4 KB blocks, as many as fit, ext4's mark.
        let s = &blocks[0].1[1024..];
        assert_eq!(blocks[0].0, 0);
        assert_eq!(u32::from_le_bytes(s[4..8].try_into().unwrap()) as u64 * 4096, size);
        assert_eq!(s[56..58], [0x53, 0xef]);
    }

    #[test]
    fn disks_are_made_once() {
        let d = std::env::temp_dir().join(format!("hf-phone-{}", std::process::id()));
        let (image, phone) = (d.join("image"), d.join("phone"));
        std::fs::create_dir_all(&image).unwrap();
        std::fs::write(image.join("encryptionkey.img"), "key").unwrap();
        disks(&image, &phone).unwrap();
        let f = File::options().read(true).write(true).open(phone.join("data.img")).unwrap();
        assert_eq!(f.metadata().unwrap().len(), 16 << 30);
        f.seek_write(b"mine", 1 << 20).unwrap();
        disks(&image, &phone).unwrap();
        let mut b = [1; 6];
        f.seek_read(&mut b, 1 << 20).unwrap();
        assert_eq!(&b, b"mine\0\0", "what a phone has stays");
        zero(&f, 1 << 20, 3).unwrap();
        f.seek_read(&mut b, 1 << 20).unwrap();
        assert_eq!(&b, b"\0\0\0e\0\0");
        let mut t = String::new();
        File::open(phone.join("metadata.img")).unwrap().read_to_string(&mut t).unwrap();
        assert_eq!(t, "key");
        drop(f);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn settings_for_its_start() {
        let boot = "major_version: 2\nparam: \"androidboot.vbmeta.size=6720\"\n";
        let (a, b) = (settings(boot, Path::new("a")), settings(boot, Path::new("b")));
        assert!(a.contains("\nandroidboot.vbmeta.size=\"6720\"\n") && a.contains("androidboot.hardware=\"ranchu\"\n"), "{a}");
        assert_ne!(a, b, "serial numbers");
    }
}
