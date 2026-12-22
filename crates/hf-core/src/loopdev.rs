//! Loop devices (`/dev/loop-control`, `/dev/block/loop<n>`), as far as
//! Android's `apexd` needs them.
//!
//! Since Android 15 or so `apexd` always attaches each APEX (a system
//! module: a file system image in an archive) to a loop device and mounts
//! it at `/apex/<name>@<version>`. HyperFluid's root has the modules
//! unpacked at `/apex/<name>`, so a device only remembers the file it was
//! given, and mounting it joins the mount point to that directory (see
//! `Vfs::mount_loop`). There is no reading the device's blocks.
//!
//! In between, `apexd` maps each loop device through dm-verity, which checks
//! blocks as they are read. The device mapper here ([`Mapper`]) keeps the
//! devices and their tables, and checks nothing: the files are the host's.

pub const CONTROL: &str = "/dev/loop-control";

const EEXIST: i64 = 17;
const ENXIO: i64 = 6;
const EBUSY: i64 = 16;
const EINVAL: i64 = 22;
const ENOTTY: i64 = 25;

/// Devices there can be.
const MAX: usize = 256;
const BLOCK: u64 = 512;

/// What a device is attached to.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Backing {
    pub file: String,
    pub size: u64,
    /// struct loop_info64, as last set.
    pub info: Vec<u8>,
}

/// What an ioctl wants done besides its return value.
pub enum Effect {
    None,
    /// Write this to the argument.
    Out(Vec<u8>),
    /// The device is attached to a file now, or no longer.
    Changed,
}

#[derive(Default)]
pub struct Loops {
    devices: Vec<Option<Backing>>,
}

/// The device number of a loop device's path, `CONTROL` being None.
pub fn device(path: &str) -> Option<Option<usize>> {
    if path == CONTROL {
        return Some(None);
    }
    let n = path.strip_prefix("/dev/block/loop").or_else(|| path.strip_prefix("/dev/loop"))?;
    let k: usize = n.parse().ok()?;
    (k < MAX && n == k.to_string()).then_some(Some(k))
}

fn u64_at(b: &[u8], i: usize) -> u64 {
    b.get(i..i + 8).map_or(0, |b| u64::from_le_bytes(b.try_into().unwrap()))
}

const INFO: usize = 232;

impl Loops {
    pub fn get(&self, k: usize) -> Option<&Backing> {
        self.devices.get(k)?.as_ref()
    }

    /// `arg`: reads that many bytes of the ioctl's argument. `file`: the
    /// path and size of the caller's open file.
    pub fn ioctl(&mut self, dev: Option<usize>, cmd: u64, arg: u64, read: impl Fn(u64) -> Result<Vec<u8>, i64>, file: impl Fn(i64) -> Result<(String, u64), i64>) -> Result<(i64, Effect), i64> {
        let arg_id = arg as u32; // (an int: the upper half may be anything)
        let Some(k) = dev else {
            return match cmd {
                // LOOP_CTL_ADD: every device exists; one in use "exists".
                0x4c80 if (arg_id as usize) < MAX => if self.get(arg_id as usize).is_some() { Err(EEXIST) } else { Ok((arg_id as i64, Effect::None)) },
                0x4c81 => if self.get(arg_id as usize).is_some() { Err(EBUSY) } else { Ok((arg_id as i64, Effect::None)) }, // LOOP_CTL_REMOVE
                0x4c82 => (0..MAX).find(|&k| self.get(k).is_none()).map(|k| (k as i64, Effect::None)).ok_or(ENXIO), // LOOP_CTL_GET_FREE
                _ => Err(EINVAL),
            };
        };
        let attach = |s: &mut Self, fd: i64, info: Vec<u8>| {
            if s.get(k).is_some() {
                return Err(EBUSY);
            }
            let (path, size) = file(fd)?;
            if s.devices.len() <= k {
                s.devices.resize(k + 1, None);
            }
            s.devices[k] = Some(Backing { file: path, size, info });
            Ok((0, Effect::Changed))
        };
        match cmd {
            0x4c00 => attach(self, arg_id as i32 as i64, vec![0; INFO]), // LOOP_SET_FD
            0x4c0a => {
                // LOOP_CONFIGURE: fd, block size, loop_info64
                let c = read(8 + INFO as u64)?;
                attach(self, u32::from_le_bytes(c[..4].try_into().unwrap()) as i32 as i64, c[8..].to_vec())
            }
            0x4c01 => {
                let d = self.devices.get_mut(k).ok_or(ENXIO)?;
                d.take().map(|_| (0, Effect::Changed)).ok_or(ENXIO) // LOOP_CLR_FD
            }
            0x4c04 => {
                let info = read(INFO as u64)?; // LOOP_SET_STATUS64
                self.devices.get_mut(k).and_then(Option::as_mut).ok_or(ENXIO)?.info = info;
                Ok((0, Effect::None))
            }
            0x4c05 => {
                let mut b = self.get(k).ok_or(ENXIO)?.info.clone(); // LOOP_GET_STATUS64
                b[40..44].copy_from_slice(&(k as u32).to_le_bytes()); // lo_number
                Ok((0, Effect::Out(b)))
            }
            // Capacity, direct I/O, block size; read-ahead, flush, read-only.
            0x4c07..=0x4c09 | 0x1261..=0x1263 | 0x125d => Ok((0, Effect::None)),
            0x8008_1272 => {
                // BLKGETSIZE64: from lo_offset, up to lo_sizelimit
                let d = self.get(k).ok_or(ENXIO)?;
                let (offset, limit) = (u64_at(&d.info, 24), u64_at(&d.info, 32));
                let size = d.size.saturating_sub(offset);
                let size = if limit != 0 { size.min(limit) } else { size };
                Ok((0, Effect::Out((size / BLOCK * BLOCK).to_le_bytes().to_vec())))
            }
            0x1268 => Ok((0, Effect::Out((BLOCK as u32).to_le_bytes().to_vec()))), // BLKSSZGET
            _ => Err(ENOTTY),
        }
    }
}

/// The device mapper's control file (Android's name, and Linux's).
pub const MAPPER: [&str; 2] = ["/dev/device-mapper", "/dev/mapper/control"];

/// The minor number of `/dev/block/dm-<n>`.
pub fn mapped(path: &str) -> Option<usize> {
    let n = path.strip_prefix("/dev/block/dm-")?;
    n.parse().ok().filter(|k: &usize| n == k.to_string())
}

/// A mapped device.
#[derive(Clone, Default, Debug)]
pub struct Mapped {
    pub name: String,
    pub uuid: String,
    pub active: bool,
    /// (first sector, sectors, target type, its parameters)
    pub table: Vec<(u64, u64, String, String)>,
}

impl Mapped {
    /// The loop devices it reads from.
    pub fn slaves(&self) -> Vec<usize> {
        let mut v: Vec<usize> = self.table.iter().flat_map(|t| t.3.split(' ')).filter_map(|w| device(w).flatten()).collect();
        v.dedup();
        v
    }
}

#[derive(Default)]
pub struct Mapper {
    devices: Vec<Option<Mapped>>,
}

/// struct dm_ioctl.
const DM: usize = 312;
const DM_ACTIVE: u32 = 1 << 5;
const DM_SUSPEND: u32 = 1 << 1;

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())]).into_owned()
}

impl Mapper {
    pub fn get(&self, k: usize) -> Option<&Mapped> {
        self.devices.get(k)?.as_ref()
    }

    /// `b`: the whole argument (`data_size` bytes of it), answered in
    /// place. Returns the device that was changed, if one was.
    pub fn ioctl(&mut self, nr: u64, b: &mut [u8]) -> Result<Option<usize>, i64> {
        if b.len() < DM {
            return Err(EINVAL);
        }
        b[0..12].copy_from_slice(&[4, 0, 0, 0, 47, 0, 0, 0, 0, 0, 0, 0]); // the interface's version
        let u32_at = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let (name, uuid, dev, flags) = (text(&b[48..176]), text(&b[176..305]), u64_at(b, 40), u32_at(b, 28));
        let find = |s: &Self| {
            let hit = |d: &Mapped| if !name.is_empty() { d.name == name } else { !uuid.is_empty() && d.uuid == uuid };
            let k = s.devices.iter().position(|d| d.as_ref().is_some_and(hit));
            k.or_else(|| (name.is_empty() && uuid.is_empty() && dev >> 8 == 253).then_some((dev & 0xff) as usize).filter(|&k| s.get(k).is_some())).ok_or(ENXIO)
        };
        let start = (u32_at(b, 16) as usize).max(DM);
        let mut changed = None;
        let k = match nr {
            0 | 1 => return Ok(None), // DM_VERSION, DM_REMOVE_ALL
            2 => {
                // DM_LIST_DEVICES: (dev, offset of the next, name)...
                let mut out = Vec::new();
                let n = self.devices.iter().flatten().count();
                for (i, (k, d)) in self.devices.iter().enumerate().filter_map(|(k, d)| Some((k, d.as_ref()?))).enumerate() {
                    let len = (12 + d.name.len() + 1).next_multiple_of(8) + 8;
                    let at = out.len();
                    out.extend((253u64 << 8 | k as u64).to_le_bytes());
                    out.extend((if i + 1 < n { len as u32 } else { 0 }).to_le_bytes());
                    out.extend(d.name.as_bytes());
                    out.resize(at + len, 0);
                }
                out.resize(out.len().max(16), 0);
                return Self::data(b, start, &out).map(|_| None);
            }
            13 => {
                // DM_LIST_VERSIONS: (offset of the next, version, target)
                let mut out = Vec::new();
                for (i, t) in ["verity", "linear", "error"].iter().enumerate() {
                    out.extend((if i < 2 { 24u32 } else { 0 }).to_le_bytes());
                    for v in [1u32, 9, 0] {
                        out.extend(v.to_le_bytes());
                    }
                    let mut n = [0u8; 8];
                    n[..t.len()].copy_from_slice(t.as_bytes());
                    out.extend(n);
                }
                return Self::data(b, start, &out).map(|_| None);
            }
            3 => {
                // DM_DEV_CREATE
                if name.is_empty() {
                    return Err(EINVAL);
                }
                if find(self).is_ok() {
                    return Err(EBUSY);
                }
                let k = self.devices.iter().position(Option::is_none).unwrap_or(self.devices.len());
                if k == self.devices.len() {
                    self.devices.push(None);
                }
                self.devices[k] = Some(Mapped { name, uuid, ..Default::default() });
                changed = Some(k);
                k
            }
            4 => {
                let k = find(self)?; // DM_DEV_REMOVE
                self.devices[k] = None;
                return Ok(Some(k));
            }
            6 => {
                let k = find(self)?; // DM_DEV_SUSPEND, or resume: the loaded table counts
                let d = self.devices[k].as_mut().unwrap();
                d.active = flags & DM_SUSPEND == 0 && !d.table.is_empty();
                changed = Some(k);
                k
            }
            9 => {
                // DM_TABLE_LOAD: (start, length, status, next, type[16], parameters)...
                let k = find(self)?;
                let (mut at, mut table) = (start, Vec::new());
                for _ in 0..u32_at(b, 20) {
                    let t = b.get(at..at + 40).ok_or(EINVAL)?;
                    table.push((u64_at(t, 0), u64_at(t, 8), text(&t[24..40]), text(&b[at + 40..])));
                    at += u32_at(t, 20) as usize;
                }
                self.devices[k].as_mut().unwrap().table = table;
                k
            }
            10 => {
                let k = find(self)?; // DM_TABLE_CLEAR
                self.devices[k].as_mut().unwrap().table.clear();
                k
            }
            12 => {
                let k = find(self)?; // DM_TABLE_STATUS
                let mut out = Vec::new();
                let d = self.get(k).unwrap();
                for (from, len, kind, params) in &d.table {
                    // (Without the table flag, verity's status: V, valid.)
                    let p = if flags & 1 << 4 != 0 { params.as_str() } else if kind == "verity" { "V" } else { "" };
                    let size = (40 + p.len() + 1).next_multiple_of(8);
                    let at = out.len();
                    out.extend(from.to_le_bytes());
                    out.extend(len.to_le_bytes());
                    out.extend(0u32.to_le_bytes());
                    out.extend(((at + size) as u32).to_le_bytes());
                    let mut n = [0u8; 16];
                    n[..kind.len().min(15)].copy_from_slice(&kind.as_bytes()[..kind.len().min(15)]);
                    out.extend(n);
                    out.extend(p.as_bytes());
                    out.resize(at + size, 0);
                }
                Self::data(b, start, &out)?;
                k
            }
            7 => find(self)?, // DM_DEV_STATUS
            _ => return Err(ENOTTY),
        };
        let d = self.get(k).unwrap();
        b[20..24].copy_from_slice(&(d.table.len() as u32).to_le_bytes());
        b[28..32].copy_from_slice(&(if d.active { DM_ACTIVE } else { 0 }).to_le_bytes());
        b[40..48].copy_from_slice(&(253u64 << 8 | k as u64).to_le_bytes());
        for (at, len, s) in [(48, 128, &d.name), (176, 129, &d.uuid)] {
            b[at..at + len].fill(0);
            b[at..at + s.len().min(len - 1)].copy_from_slice(&s.as_bytes()[..s.len().min(len - 1)]);
        }
        Ok(changed)
    }

    fn data(b: &mut [u8], start: usize, out: &[u8]) -> Result<(), i64> {
        b[16..20].copy_from_slice(&(start as u32).to_le_bytes());
        match b.get_mut(start..start + out.len()) {
            Some(to) => to.copy_from_slice(out),
            None => {
                let f = u32::from_le_bytes(b[28..32].try_into().unwrap()) | 1 << 8; // DM_BUFFER_FULL
                b[28..32].copy_from_slice(&f.to_le_bytes());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_a_verity_device() {
        let mut m = Mapper::default();
        let arg = |name: &str, targets: u32, extra: &[u8]| {
            let mut b = vec![0u8; DM];
            b[16..20].copy_from_slice(&(DM as u32).to_le_bytes());
            b[20..24].copy_from_slice(&targets.to_le_bytes());
            b[48..48 + name.len()].copy_from_slice(name.as_bytes());
            b.extend(extra);
            b.resize(DM + 512, 0);
            b
        };
        let mut b = arg("a@1", 0, &[]);
        b[176..180].copy_from_slice(b"uuid");
        assert_eq!(m.ioctl(3, &mut b), Ok(Some(0)));
        assert_eq!(u64_at(&b, 40), 253 << 8);
        assert_eq!(m.ioctl(3, &mut arg("a@1", 0, &[])), Err(EBUSY));
        let params = b"1 /dev/block/loop7 /dev/block/loop7 4096 4096 10 10 sha256 00 00\0";
        let mut t = vec![0u8; 40];
        t[8..16].copy_from_slice(&80u64.to_le_bytes());
        t[20..24].copy_from_slice(&112u32.to_le_bytes());
        t[24..30].copy_from_slice(b"verity");
        t.extend(params);
        assert_eq!(m.ioctl(9, &mut arg("a@1", 1, &t)), Ok(None));
        assert!(!m.get(0).unwrap().active);
        assert_eq!(m.ioctl(6, &mut arg("a@1", 0, &[])), Ok(Some(0)));
        assert_eq!((m.get(0).unwrap().active, m.get(0).unwrap().slaves()), (true, vec![7]));
        let mut b = arg("a@1", 0, &[]);
        b[28] = 1 << 4;
        m.ioctl(12, &mut b).unwrap();
        assert_eq!((u64_at(&b, DM + 8), text(&b[DM + 24..DM + 40]), &b[DM + 40..DM + 40 + params.len()]), (80, "verity".to_string(), &params[..]));
        let mut b = arg("", 0, &[]);
        m.ioctl(2, &mut b).unwrap();
        assert_eq!((u64_at(&b, DM), text(&b[DM + 12..DM + 40])), (253 << 8, "a@1".to_string()));
        assert_eq!((m.ioctl(4, &mut arg("a@1", 0, &[])), m.ioctl(7, &mut arg("a@1", 0, &[]))), (Ok(Some(0)), Err(ENXIO)));
        assert_eq!((mapped("/dev/block/dm-3"), mapped("/dev/block/dm-x")), (Some(3), None));
    }

    #[test]
    fn devices_attach_and_let_go() {
        assert_eq!(device("/dev/loop-control"), Some(None));
        assert_eq!((device("/dev/block/loop12"), device("/dev/loop3")), (Some(Some(12)), Some(Some(3))));
        assert!(["/dev/block/loop", "/dev/block/loop01", "/dev/block/loop999", "/dev/null"].iter().all(|p| device(p).is_none()));
        let mut l = Loops::default();
        let file = |fd: i64| if fd == 9 { Ok(("/system/apex/a.apex".to_string(), 10_000)) } else { Err(9) };
        let none = |_: u64| -> Result<Vec<u8>, i64> { Err(14) };
        assert_eq!(l.ioctl(None, 0x4c82, 0, none, file).unwrap().0, 0);
        // LOOP_CONFIGURE with an offset and a size limit
        let config = |fd: u32| {
            let mut c = vec![0u8; 8 + INFO];
            c[..4].copy_from_slice(&fd.to_le_bytes());
            c[8 + 24..8 + 32].copy_from_slice(&4096u64.to_le_bytes());
            c[8 + 32..8 + 40].copy_from_slice(&5000u64.to_le_bytes());
            c
        };
        assert_eq!(l.ioctl(Some(0), 0x4c0a, 1, |_| Ok(config(5)), file).err(), Some(9));
        assert!(matches!(l.ioctl(Some(0), 0x4c0a, 1, |_| Ok(config(9)), file), Ok((0, Effect::Changed))));
        assert_eq!(l.ioctl(Some(0), 0x4c0a, 1, |_| Ok(config(9)), file).err(), Some(EBUSY));
        assert_eq!((l.ioctl(None, 0x4c82, 0, none, file).unwrap().0, l.get(0).unwrap().file.as_str()), (1, "/system/apex/a.apex"));
        assert_eq!(l.ioctl(None, 0x4c80, 0, none, file).err(), Some(EEXIST));
        let Ok((0, Effect::Out(size))) = l.ioctl(Some(0), 0x8008_1272, 1, none, file) else { panic!() };
        assert_eq!(u64_at(&size, 0), 4608, "whole blocks of the 5000 bytes");
        assert!(matches!(l.ioctl(Some(0), 0x4c01, 0, none, file), Ok((0, Effect::Changed))));
        assert_eq!(l.ioctl(Some(0), 0x4c05, 0, none, file).err(), Some(ENXIO));
    }
}
