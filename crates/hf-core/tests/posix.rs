//! Files, threads and processes: runs guest/posix with a temporary host
//! folder as its `/`.

use std::path::PathBuf;

use hf_core::linux::{Outcome, Process, DEFAULT_RAM};

const POSIX: &[u8] = include_bytes!("fixtures/posix.elf");

fn temp_root(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hf-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn files_threads_and_processes() {
    let root = temp_root("posix");
    std::fs::write(root.join("input.txt"), "seed file from the host\n").unwrap();
    std::fs::write(root.join("posix"), POSIX).unwrap(); // the guest execs itself

    let mut p = Process::from_elf(POSIX, &["/posix"], &[], DEFAULT_RAM, Some(root.clone())).unwrap();
    let mut out = Vec::new();
    let r = p.run(&mut out, 200_000_000).unwrap_or_else(|f| panic!("guest faulted: {f}\n{}", String::from_utf8_lossy(&out)));
    let out = String::from_utf8_lossy(&out).into_owned();

    assert_eq!(r, Outcome::Exited(0), "{out}");
    assert!(out.contains("0 checks failed"), "{out}");
    assert!(out.contains("(written through a dup of stdout)"), "{out}");
    assert_eq!(std::fs::read_to_string(root.join("out.txt")).unwrap(), "written by the guest\n");
    assert!(!root.join("work").exists(), "guest should have removed /work");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn guest_cannot_escape_its_root() {
    use hf_core::vfs::{normalize, Vfs};
    assert_eq!(normalize("/", "../../etc/passwd"), "/etc/passwd");
    assert_eq!(normalize("/a/b", "../../../x"), "/x");
    let root = temp_root("escape");
    let vfs = Vfs::new(Some(root.clone()));
    assert_eq!(vfs.host_path(&normalize("/", "../../secret")).unwrap(), root.join("secret"));
    // Names that are one component to the guest but a path to the host.
    let outside = temp_root("outside-direct");
    std::fs::write(outside.join("secret.txt"), "host secret").unwrap();
    let host = outside.join("secret.txt").to_string_lossy().replace('\\', "/");
    let mut vfs = Vfs::new(Some(root.clone()));
    for evil in [format!("/{host}"), format!("/..\\..\\{}", host.trim_start_matches(|c| c != '/')), "/a:b".into()] {
        assert!(vfs.read_file(&evil).is_err(), "{evil} reached the host");
        assert!(vfs.open(-100, &evil, 0).is_err(), "{evil} reached the host");
        assert!(vfs.host_path(&evil).is_none_or(|p| p.starts_with(&root)), "{evil} maps outside the root");
    }
    let _ = std::fs::remove_dir_all(&outside);
    let _ = std::fs::remove_dir_all(&root);
}

/// Make a host directory link `link` -> `target`: a symlink where allowed,
/// else (Windows without Developer Mode) a junction, which any user can make.
fn host_dir_link(target: &std::path::Path, link: &std::path::Path) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link).is_ok();
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(target, link).is_ok()
            || std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .is_ok_and(|o| o.status.success())
    }
}

#[test]
fn host_links_in_the_root_cannot_reach_outside() {
    use hf_core::vfs::{Vfs, O_NOFOLLOW};
    let outside = temp_root("outside");
    std::fs::write(outside.join("secret.txt"), "host secret").unwrap();
    let root = temp_root("linkroot");
    std::fs::create_dir_all(root.join("data")).unwrap();
    std::fs::write(root.join("data/secret.txt"), "guest file").unwrap();
    // A link in the root whose target is an absolute *host* path.
    if !host_dir_link(&outside, &root.join("escape")) {
        eprintln!("skipped: cannot create a directory link on this host");
        return;
    }
    assert!(root.join("escape/secret.txt").exists(), "the host itself follows the link");
    let mut vfs = Vfs::new(Some(root.clone()));
    // The guest sees the link's target as a guest path, which doesn't exist.
    let r = vfs.open(-100, "/escape/secret.txt", 0);
    assert!(r.is_err(), "guest opened a file outside its root through a host link");
    assert!(vfs.read_file("/escape/secret.txt").is_err());
    assert!(vfs.stat_path("/escape").is_err());
    // The link itself is visible as a link, and O_NOFOLLOW refuses it.
    assert_eq!(vfs.lstat_path("/escape").unwrap().mode & 0o170000, 0o120000);
    assert_eq!(vfs.open(-100, "/escape", O_NOFOLLOW), Err(40)); // ELOOP
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&outside);
}

#[test]
fn guest_symlinks_resolve_inside_the_root() {
    use hf_core::vfs::Vfs;
    let root = temp_root("symroot");
    std::fs::create_dir_all(root.join("bin")).unwrap();
    std::fs::write(root.join("bin/busybox"), "applet").unwrap();
    let vfs = Vfs::new(Some(root.clone()));
    match vfs.symlink("/bin/busybox", "/bin/sh") {
        Ok(()) => {}
        Err(1) => {
            eprintln!("skipped: this host does not allow creating symlinks (EPERM)");
            return;
        }
        Err(e) => panic!("symlink failed: {e}"),
    }
    vfs.symlink("../bin/busybox", "/bin/rel").unwrap();
    vfs.symlink("loop2", "/bin/loop1").unwrap();
    vfs.symlink("loop1", "/bin/loop2").unwrap();
    assert_eq!(vfs.readlink("/bin/sh").unwrap(), "/bin/busybox");
    // Absolute and relative targets both resolve within the guest.
    assert_eq!(vfs.read_file("/bin/sh").unwrap(), b"applet");
    assert_eq!(vfs.read_file("/bin/rel").unwrap(), b"applet");
    assert_eq!(vfs.walk("/bin/sh", true).unwrap(), "/bin/busybox");
    assert_eq!(vfs.read_file("/bin/loop1"), Err(40)); // ELOOP
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn dynamic_binary_without_root_explains_what_is_missing() {
    // Patch the selftest ELF into one that requests an interpreter by turning
    // its first program header into PT_INTERP pointing at a path string.
    let mut elf = include_bytes!("fixtures/selftest.elf").to_vec();
    let phoff = u64::from_le_bytes(elf[32..40].try_into().unwrap()) as usize;
    let path = b"/system/bin/linker64\0";
    let at = elf.len();
    elf.extend_from_slice(path);
    elf[phoff..phoff + 4].copy_from_slice(&3u32.to_le_bytes()); // PT_INTERP
    elf[phoff + 8..phoff + 16].copy_from_slice(&(at as u64).to_le_bytes());
    elf[phoff + 32..phoff + 40].copy_from_slice(&(path.len() as u64).to_le_bytes());
    let err = Process::from_elf(&elf, &["x"], &[], DEFAULT_RAM, None).err().unwrap();
    assert!(err.contains("/system/bin/linker64"), "{err}");
}
