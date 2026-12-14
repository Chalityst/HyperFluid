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
