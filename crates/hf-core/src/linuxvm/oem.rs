//! What HyperFluid adds to Android's files: a small read-only partition
//! of its own at `/oem`, where Android looks for a maker's settings. The
//! image itself stays as it is.
//!
//! The partition is an EROFS image made here; a line more in the list of
//! partitions (fstab) of the start-up files gets it mounted.

use std::collections::BTreeMap;

/// Its PCI slot, and the name Linux gives it: the fifth disk.
pub const SLOT: u8 = 7;
const LINE: &[u8] = b"/dev/block/vde /oem erofs ro wait,nofail,first_stage_mount\n";
const FSTAB: &[u8] = b"first_stage_ramdisk/fstab.ranchu";

/// The files there: Android's Ethernet service only starts on a device
/// that says it has a socket.
pub fn files() -> Vec<(&'static str, &'static [u8])> {
    let mut v = Vec::new();
    if crate::inet::on() {
        v.push(("etc/permissions/android.hardware.ethernet.xml", crate::desktop::WIRED.data));
    }
    v
}

const BLOCK: usize = 4096;
/// Room for an inode and its label.
const INODE: usize = 96;
/// What SELinux calls files there.
const LABEL: &[u8] = b"u:object_r:oemfs:s0\0";

enum Node {
    File(Vec<u8>),
    Dir(BTreeMap<String, usize>),
}

/// An EROFS image of these files (nothing compressed).
pub fn image(files: &[(&str, &[u8])]) -> Vec<u8> {
    // Every file and folder; the first is the root.
    let mut nodes = vec![(Node::Dir(BTreeMap::new()), 0)];
    for (path, data) in files {
        let mut at = 0;
        let mut names = path.split('/').peekable();
        while let Some(name) = names.next() {
            let next = nodes.len();
            let Node::Dir(d) = &mut nodes[at].0 else { break };
            let there = *d.entry(name.to_string()).or_insert(next);
            if there == next {
                nodes.push((if names.peek().is_some() { Node::Dir(BTreeMap::new()) } else { Node::File(data.to_vec()) }, at));
            }
            at = there;
        }
    }
    let first = 1 + (nodes.len() * INODE).div_ceil(BLOCK);
    let mut out = vec![0u8; first * BLOCK];
    let nid = |i: usize| (i * INODE / 32) as u64;
    for (i, (node, parent)) in nodes.iter().enumerate() {
        let (mode, links, data) = match node {
            Node::File(d) => (0o100644u16, 1u16, d.clone()),
            Node::Dir(d) => {
                // (All in one block: these folders are small.)
                let mut all: Vec<(&str, usize, u8)> = vec![(".", i, 2), ("..", *parent, 2)];
                all.extend(d.iter().map(|(n, &k)| (n.as_str(), k, if matches!(nodes[k].0, Node::Dir(_)) { 2 } else { 1 })));
                all.sort();
                let mut b = Vec::new();
                let mut name = all.len() * 12;
                for (n, k, kind) in &all {
                    b.extend(nid(*k).to_le_bytes());
                    b.extend((name as u16).to_le_bytes());
                    b.extend([*kind, 0]);
                    name += n.len();
                }
                all.iter().for_each(|a| b.extend(a.0.bytes()));
                (0o040755, 2 + all.iter().skip(2).filter(|a| a.2 == 2).count() as u16, b)
            }
        };
        let block = out.len() / BLOCK;
        let p = &mut out[BLOCK + i * INODE..][..INODE];
        let label = (4 + 7 + LABEL.len()).next_multiple_of(4);
        p[2..4].copy_from_slice(&((label / 4 + 1) as u16).to_le_bytes());
        p[4..6].copy_from_slice(&mode.to_le_bytes());
        p[6..8].copy_from_slice(&links.to_le_bytes());
        p[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        p[16..20].copy_from_slice(&(block as u32).to_le_bytes());
        p[20..24].copy_from_slice(&(i as u32 + 1).to_le_bytes());
        // The label: after a header of 12 bytes, `security.` + `selinux`.
        let x = &mut p[32 + 12..];
        (x[0], x[1], x[2]) = (7, 6, LABEL.len() as u8);
        x[4..11].copy_from_slice(b"selinux");
        x[11..11 + LABEL.len()].copy_from_slice(LABEL);
        out.extend(&data);
        out.resize(out.len().next_multiple_of(BLOCK), 0);
    }
    let blocks = (out.len() / BLOCK) as u32;
    let s = &mut out[1024..1152];
    s[..4].copy_from_slice(&0xe0f5_e1e2u32.to_le_bytes());
    s[12] = 12; // blocks of 4096
    s[16..24].copy_from_slice(&(nodes.len() as u64).to_le_bytes());
    s[36..40].copy_from_slice(&blocks.to_le_bytes());
    s[40..44].copy_from_slice(&1u32.to_le_bytes()); // where the inodes are
    s[64..67].copy_from_slice(b"oem");
    out
}

/// The start-up files with the partition in their list, or `None` if they
/// aren't an Android emulator's.
pub fn ramdisk(initrd: &[u8]) -> Option<Vec<u8>> {
    let mut all = unpacked(initrd)?;
    let list = find(&all, FSTAB)?;
    let list = [list, if list.ends_with(b"\n") { b"" } else { b"\n" }, LINE].concat();
    // (Of two files with a name the later one counts.)
    all.resize(all.len().next_multiple_of(512), 0);
    super::cpio(&mut all, std::str::from_utf8(FSTAB).unwrap(), 0o100644, (0, 0), &list);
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
    use crate::ext4::Fs;

    #[test]
    fn our_own_reader_reads_it() {
        let b = image(&[("etc/permissions/a.xml", b"<a/>"), ("etc/b", &[7; 5000]), ("z", b"")]);
        let path = std::env::temp_dir().join(format!("hf-oem-{}.img", std::process::id()));
        std::fs::write(&path, &b).unwrap();
        let mut e = crate::erofs::Erofs::open(crate::ext4::Source::Raw(std::fs::File::open(&path).unwrap(), 0)).unwrap();
        let mut read = |path: &str| {
            let mut at = e.root();
            for name in path.split('/') {
                let i = e.inode(at).unwrap();
                at = e.read_dir(&i).unwrap().into_iter().find(|x| x.0 == name).unwrap().1;
            }
            let i = e.inode(at).unwrap();
            e.read_file(&i).unwrap()
        };
        assert_eq!(read("etc/permissions/a.xml"), b"<a/>");
        assert_eq!(read("etc/b"), [7; 5000]);
        assert!(read("z").is_empty());
        let _ = std::fs::remove_file(path);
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
        assert!(tail.contains("system /system\n/dev/block/vde /oem"));
        assert!(ramdisk(&[2, 0x21, 0x4c, 0x18, 9, 0, 0, 0, 1]).is_none());
    }
}
