//! What HyperFluid adds to Android's files: settings, its home screen and
//! its look (see [`crate::desktop`]). The image itself stays as it is.
//!
//! Android gets a `/product` partition made here, an EROFS image with all the
//! files of the image's and ours. Only the list of files and ours are in
//! memory; the contents of the others are read from the image, where they
//! are. A line more in the list of partitions (fstab) of the start-up files
//! mounts it over the image's own.
//!
//! (An overlayfs would be simpler, but SELinux keeps apps from using files
//! through one that the kernel mounted.)

use super::pci::{Piece, Store};
use crate::desktop::Own;
use crate::ext4::{Ext4, Fs, S_IFDIR, S_IFLNK, S_IFREG};
use std::collections::BTreeMap;
use std::path::Path;

/// Its PCI slot, and the name Linux gives it: the fifth disk.
pub const SLOT: u8 = 7;
const LINE: &str = "/dev/block/vde /product erofs ro wait,nofail,first_stage_mount\n";
const FSTAB: &str = "first_stage_ramdisk/fstab.ranchu";

const BLOCK: usize = 4096;
/// Room for an inode and its label.
const INODE: usize = 128;
const SYSTEM_FILE: &[u8] = b"u:object_r:system_file:s0\0";

/// Services for radios that this computer hasn't got. Left on, Bluetooth's
/// asks for its chip for ever and keeps a processor busy.
/// (They are the vendor's: init doesn't let this partition redefine them.)
const SERVICES: (&str, &str) = ("etc/init/hyperfluid.rc", "\
on property:init.svc.vendor.bluetooth-default=running
    stop vendor.bluetooth-default

on property:init.svc.vendor.bluetooth.ranging-default=running
    stop vendor.bluetooth.ranging-default
");
/// What the device hasn't got. Bluetooth is not among it, though there is
/// none: Settings' page for sound stops without. The feature of ours has
/// HyperFluid's home screen switch it off (`shell/`, HomeActivity).
const RADIOS: (&str, &str) = ("etc/sysconfig/hyperfluid-radios.xml", r#"<?xml version="1.0" encoding="utf-8"?>
<config>
    <feature name="com.hyperfluid.bluetooth_off" />
    <unavailable-feature name="android.hardware.bluetooth_le" />
    <unavailable-feature name="android.hardware.bluetooth_le.channel_sounding" />
    <unavailable-feature name="android.hardware.uwb" />
    <unavailable-feature name="android.hardware.thread_network" />
</config>
"#);

enum Data {
    Memory(Vec<u8>),
    /// Places in the image (`None`: zeros; whole blocks), and the size.
    Image(Vec<(Option<u64>, u64)>, u64),
    Folder(BTreeMap<String, usize>),
}

struct Node {
    data: Data,
    parent: usize,
    /// As the image has them: type, permissions.
    mode: u16,
    /// What SELinux calls it, with a 0 at the end.
    label: Vec<u8>,
}

/// The partition, from the disk with Android's image.
pub fn disk(system: &Path) -> std::io::Result<(Store, u64)> {
    let mut nodes = product(system)?;
    let device = crate::device::current();
    let ours = crate::desktop::files(device.desktop);
    for f in ours {
        put(&mut nodes, place(f), f.data);
    }
    for (path, text) in [SERVICES, RADIOS] {
        put(&mut nodes, path, text.as_bytes());
    }
    properties(&mut nodes, device, ours, system)?;
    if let Some(secret) = super::share::start() {
        put(&mut nodes, super::share::SECRET.0, secret.as_bytes());
        nodes.last_mut().unwrap().label = super::share::SECRET.1.to_vec();
    }
    let (pieces, size) = image(nodes);
    Ok((Store::Pieces(std::fs::File::open(system)?, pieces), size))
}

/// Where on `/product` a file goes: Android treats that partition as it does
/// `/system` and `/vendor` for these.
fn place(f: &Own) -> &'static str {
    ["/system/", "/vendor/", "/product/"].iter().find_map(|p| f.path.strip_prefix(p)).unwrap_or(f.path.trim_start_matches('/'))
}

/// Add ours to the properties: these are loaded after all others.
fn properties(nodes: &mut Vec<Node>, device: &crate::device::Device, ours: &[Own], system: &Path) -> std::io::Result<()> {
    const PATH: &str = "etc/build.prop";
    let mut fs = product_fs(system)?.0;
    let i = fs.lookup(PATH)?;
    let mut b = fs.read_file(&i)?;
    let text = String::from_utf8_lossy(&b).into_owned();
    let fingerprint = text.lines().find_map(|l| l.strip_prefix("ro.product.build.fingerprint="));
    b.extend(b"\n");
    b.extend(device.props(fingerprint).bytes());
    b.extend(crate::desktop::product_props(device.desktop).unwrap_or_default().bytes());
    // The package manager looks at all apps anew when the build has changed:
    // it must when our files or the mode have.
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut mix = |b: &[u8]| b.iter().for_each(|&b| hash = (hash ^ b as u64).wrapping_mul(0x100_0000_01b3));
    for f in ours {
        mix(f.path.as_bytes());
        mix(f.data);
    }
    mix(RADIOS.1.as_bytes());
    mix(&b);
    b.extend(format!("ro.odm.build.fingerprint={}-hf{hash:016x}\n", fingerprint.unwrap_or("hyperfluid")).bytes());
    put(nodes, PATH, &b);
    Ok(())
}

/// The image's `/product`, and where in the file it begins.
fn product_fs(image: &Path) -> std::io::Result<(Ext4, u64)> {
    let parts = crate::ext4::partitions(image)?;
    let at = parts.iter().find(|p| p.0 == "product").ok_or(std::io::ErrorKind::NotFound)?.1;
    Ok((Ext4::open(image, at)?, at))
}

/// All its files and folders; the first is the root.
fn product(image: &Path) -> std::io::Result<Vec<Node>> {
    let (mut fs, base) = product_fs(image)?;
    let mut nodes = vec![root()];
    let mut folders = vec![(0, fs.root())];
    while let Some((parent, n)) = folders.pop() {
        let dir = fs.inode(n)?;
        for (name, n) in fs.read_dir(&dir)? {
            let i = fs.inode(n)?;
            let next = nodes.len();
            let data = match i.kind() {
                S_IFDIR => {
                    folders.push((next, n));
                    Data::Folder(BTreeMap::new())
                }
                S_IFREG => match fs.places(&i)? {
                    Some(p) => Data::Image(p.into_iter().map(|(at, len)| (at.map(|a| base + a), len)).collect(), i.size),
                    None => Data::Memory(fs.read_file(&i)?),
                },
                S_IFLNK => Data::Memory(fs.read_file(&i)?),
                _ => continue,
            };
            let label = fs.label(n)?.unwrap_or(SYSTEM_FILE.to_vec());
            nodes.push(Node { data, parent, mode: i.mode, label });
            if let Data::Folder(d) = &mut nodes[parent].data {
                d.insert(name, next);
            }
        }
    }
    Ok(nodes)
}

fn root() -> Node {
    Node { data: Data::Folder(BTreeMap::new()), parent: 0, mode: 0o40755, label: SYSTEM_FILE.to_vec() }
}

/// Add a file, or put it in place of the one there.
fn put(nodes: &mut Vec<Node>, path: &str, data: &[u8]) {
    let mut at = 0;
    let mut names = path.split('/').peekable();
    while let Some(name) = names.next() {
        let next = nodes.len();
        let Data::Folder(d) = &mut nodes[at].data else { return };
        let there = *d.entry(name.to_string()).or_insert(next);
        if there == next {
            nodes.push(Node { parent: at, ..root() });
        }
        if names.peek().is_none() {
            nodes[there].data = Data::Memory(data.to_vec());
            nodes[there].mode = 0o100644;
        }
        at = there;
    }
}

/// An EROFS image of these (nothing compressed): its pieces, and its size.
fn image(nodes: Vec<Node>) -> (Vec<(u64, u64, Piece)>, u64) {
    let nid = |i: usize| (i * INODE / 32) as u64;
    let kind = |i: usize| match nodes[i].mode & 0xf000 {
        S_IFDIR => 2u8,
        S_IFLNK => 7,
        _ => 1,
    };
    let count = nodes.len();
    let mut head = vec![0u8; (1 + (count * INODE).div_ceil(BLOCK)) * BLOCK];
    // Contents begin after the inodes, each file at a block of its own.
    let mut at = head.len() as u64;
    let mut pieces = Vec::new();
    let folders: Vec<Option<(Vec<u8>, u16)>> = nodes.iter().enumerate().map(|(i, n)| {
        let Data::Folder(d) = &n.data else { return None };
        let mut all: Vec<(&str, usize)> = vec![(".", i), ("..", n.parent)];
        all.extend(d.iter().map(|(n, &k)| (n.as_str(), k)));
        all.sort();
        let links = all.iter().filter(|a| kind(a.1) == 2).count() as u16;
        // As many as fit in a block, then the next one.
        let (mut b, mut left) = (Vec::<u8>::new(), &all[..]);
        while !left.is_empty() {
            b.resize(b.len().next_multiple_of(BLOCK), 0);
            let mut room = BLOCK;
            let fit = left.iter().take_while(|a| {
                let need = 12 + a.0.len();
                let ok = need <= room;
                room = room.saturating_sub(need);
                ok
            });
            let (now, later) = left.split_at(fit.count().max(1));
            let mut name = now.len() * 12;
            for (n, k) in now {
                b.extend(nid(*k).to_le_bytes());
                b.extend((name as u16).to_le_bytes());
                b.extend([kind(*k), 0]);
                name += n.len();
            }
            now.iter().for_each(|a| b.extend(a.0.bytes()));
            left = later;
        }
        Some((b, links))
    }).collect();
    for (i, (node, folder)) in nodes.into_iter().zip(folders).enumerate() {
        let start = at;
        let mut links = 1;
        let mut add = |len: u64, p: Option<Piece>| {
            pieces.extend(p.map(|p| (at, len, p)));
            at = (at + len).next_multiple_of(BLOCK as u64);
        };
        let size = match (node.data, folder) {
            (_, Some((b, n))) => {
                links = n;
                let size = b.len() as u64;
                add(size, Some(Piece::Memory(b)));
                size
            }
            (Data::Memory(b), _) => {
                let size = b.len() as u64;
                add(size, Some(Piece::Memory(b)));
                size
            }
            (Data::Image(places, size), _) => {
                places.into_iter().for_each(|(from, len)| add(len, from.map(Piece::File)));
                size
            }
            (Data::Folder(_), None) => 0,
        };
        let (p, label) = (&mut head[BLOCK + i * INODE..][..INODE], &node.label);
        let room = (4 + 7 + label.len()).next_multiple_of(4);
        p[2..4].copy_from_slice(&((room / 4 + 1) as u16).to_le_bytes());
        p[4..6].copy_from_slice(&node.mode.to_le_bytes());
        p[6..8].copy_from_slice(&links.to_le_bytes());
        p[8..12].copy_from_slice(&(size as u32).to_le_bytes());
        p[16..20].copy_from_slice(&((start / BLOCK as u64) as u32).to_le_bytes());
        p[20..24].copy_from_slice(&(i as u32 + 1).to_le_bytes());
        // The label: after a header of 12 bytes, `security.` + `selinux`.
        let x = &mut p[32 + 12..];
        (x[0], x[1], x[2]) = (7, 6, label.len() as u8);
        x[4..11].copy_from_slice(b"selinux");
        x[11..11 + label.len()].copy_from_slice(label);
    }
    let s = &mut head[1024..1152];
    s[..4].copy_from_slice(&0xe0f5_e1e2u32.to_le_bytes());
    s[12] = 12; // blocks of 4096
    s[16..24].copy_from_slice(&(count as u64).to_le_bytes());
    s[36..40].copy_from_slice(&((at / BLOCK as u64) as u32).to_le_bytes());
    s[40..44].copy_from_slice(&1u32.to_le_bytes()); // where the inodes are
    s[64..71].copy_from_slice(b"product");
    pieces.insert(0, (0, head.len() as u64, Piece::Memory(head)));
    (pieces, at)
}

/// The start-up files with our `/product` in their list, or `None` if they
/// aren't an Android emulator's.
pub fn ramdisk(initrd: &[u8]) -> Option<Vec<u8>> {
    let mut all = unpacked(initrd)?;
    let list = find(&all, FSTAB.as_bytes())?;
    let list = [list, if list.ends_with(b"\n") { b"" } else { b"\n" }, LINE.as_bytes()].concat();
    // (Of two files with a name the later one counts.)
    all.resize(all.len().next_multiple_of(512), 0);
    super::cpio(&mut all, FSTAB, 0o100644, (0, 0), &list);
    super::cpio(&mut all, "TRAILER!!!", 0, (0, 0), &[]);
    Some(all)
}

/// The kernel's LZ4 format, or files as they are.
fn unpacked(b: &[u8]) -> Option<Vec<u8>> {
    const MAGIC: &[u8] = &[2, 0x21, 0x4c, 0x18];
    if b.starts_with(b"070701") {
        return Some(b.to_vec());
    }
    let mut left = b.strip_prefix(MAGIC)?;
    let mut out = Vec::new();
    while left.len() > 4 {
        if let Some(rest) = left.strip_prefix(MAGIC) {
            left = rest;
            continue;
        }
        let n = u32::from_le_bytes(left[..4].try_into().unwrap()) as usize;
        if n == 0 {
            break;
        }
        crate::erofs::lz4_all(left.get(4..4 + n)?, &mut out, 8 << 20).ok()?;
        left = &left[4 + n..];
    }
    Some(out)
}

/// A file in (several) cpio archives one after the other.
fn find<'a>(b: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let mut at = 0;
    while at + 110 < b.len() {
        if b[at] == 0 {
            at += 1;
            continue;
        }
        if !b[at..].starts_with(b"070701") {
            return None;
        }
        let field = |i: usize| usize::from_str_radix(std::str::from_utf8(&b[at + 6 + 8 * i..at + 14 + 8 * i]).ok()?, 16).ok();
        let (size, len) = (field(6)?, field(11)?);
        let data = (at + 110 + len).next_multiple_of(4);
        if b.get(at + 110..(at + 110 + len).checked_sub(1)?)? == name {
            return b.get(data..data + size);
        }
        at = (data + size).next_multiple_of(4);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn our_own_reader_reads_it() {
        let dir = std::env::temp_dir();
        let (from, to) = (dir.join(format!("hf-from-{}.img", std::process::id())), dir.join(format!("hf-product-{}.img", std::process::id())));
        let blocks: Vec<u8> = (0..3u8).flat_map(|k| vec![k + 1; BLOCK]).collect();
        std::fs::write(&from, &blocks).unwrap();
        let mut nodes = vec![root()];
        put(&mut nodes, "etc/permissions/a.xml", b"<b/>");
        put(&mut nodes, "etc/permissions/a.xml", b"<a/>");
        put(&mut nodes, "z", b"");
        put(&mut nodes, "app", b"");
        let app = nodes.len() - 1;
        nodes[app].data = Data::Image(vec![(Some(2 * BLOCK as u64), BLOCK as u64), (None, BLOCK as u64), (Some(0), BLOCK as u64)], 9000);
        // (More names than fit in one block.)
        (0..200).for_each(|i| put(&mut nodes, &format!("many/a rather long name for a file {i:03}"), &[i]));
        let (pieces, size) = image(nodes);
        let store = Store::Pieces(std::fs::File::open(&from).unwrap(), pieces);
        let mut b = vec![0; size as usize];
        let mut at = 0;
        while at < b.len() {
            let n = store.read(&mut b[at..], at as u64).unwrap();
            assert!(n > 0);
            at += n;
        }
        std::fs::write(&to, &b).unwrap();
        let mut e = crate::erofs::Erofs::open(crate::ext4::Source::Raw(std::fs::File::open(&to).unwrap(), 0)).unwrap();
        let mut read = |path: &str| {
            let i = e.lookup(path).unwrap();
            e.read_file(&i).unwrap()
        };
        assert_eq!(read("etc/permissions/a.xml"), b"<a/>");
        assert_eq!(read("app"), [vec![3; BLOCK], vec![0; BLOCK], vec![1; 9000 - 2 * BLOCK]].concat());
        assert!(read("z").is_empty());
        (0..200).for_each(|i| assert_eq!(read(&format!("many/a rather long name for a file {i:03}")), [i]));
        let _ = (std::fs::remove_file(from), std::fs::remove_file(to));
    }

    #[test]
    fn a_line_more_in_the_list() {
        let mut b = Vec::new();
        super::super::cpio(&mut b, "init", 0o100755, (0, 0), b"code");
        assert!(ramdisk(&b).is_none());
        super::super::cpio(&mut b, "TRAILER!!!", 0, (0, 0), &[]);
        super::super::cpio(&mut b, "first_stage_ramdisk/fstab.ranchu", 0o100644, (0, 0), b"system /system");
        let r = ramdisk(&b).unwrap();
        let tail = String::from_utf8_lossy(&r[b.len()..]).into_owned();
        assert!(tail.contains("system /system\n/dev/block/vde /product"));
        assert!(ramdisk(&[2, 0x21, 0x4c, 0x18, 9, 0, 0, 0, 1]).is_none());
    }
}
