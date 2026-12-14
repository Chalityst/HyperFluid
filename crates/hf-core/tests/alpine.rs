//! Opt-in: real dynamically linked programs from Alpine Linux (musl).
//!
//! Runs Alpine's BusyBox through musl's real dynamic linker
//! (/lib/ld-musl-aarch64.so.1). Needs an extracted Alpine AArch64 minirootfs:
//!
//!   ./guest/fetch-alpine.sh /path/to/alpine-root
//!   HF_ALPINE_ROOT=/path/to/alpine-root cargo test --test alpine
//!
//! Skipped (passes trivially) when HF_ALPINE_ROOT is not set.

use std::path::{Path, PathBuf};

use hf_core::linux::{Outcome, Process, DEFAULT_RAM};

fn root() -> Option<PathBuf> {
    let r = PathBuf::from(std::env::var_os("HF_ALPINE_ROOT")?);
    if !r.join("bin/busybox").is_file() {
        panic!("HF_ALPINE_ROOT={} has no bin/busybox", r.display());
    }
    Some(r)
}

fn busybox(root: &Path, args: &[&str]) -> (Outcome, String) {
    let exe = std::fs::read(root.join("bin/busybox")).unwrap();
    let mut argv = vec!["/bin/busybox"];
    argv.extend(args);
    let mut p = Process::from_elf(&exe, &argv, &["PATH=/bin:/usr/bin", "HOME=/root"], DEFAULT_RAM, Some(root.to_path_buf())).unwrap();
    let mut out = Vec::new();
    let r = p.run(&mut out, 2_000_000_000).unwrap_or_else(|f| panic!("busybox {args:?} faulted: {f}"));
    (r, String::from_utf8_lossy(&out).into_owned())
}

#[test]
fn busybox_through_musl_dynamic_linker() {
    let Some(root) = root() else {
        eprintln!("skipped: set HF_ALPINE_ROOT (see guest/fetch-alpine.sh)");
        return;
    };
    let cases: &[(&[&str], &str)] = &[
        (&["echo", "hello from Alpine"], "hello from Alpine\n"),
        (&["uname", "-m"], "aarch64\n"),
        (&["sh", "-c", "for i in 1 2 3; do printf '%s,' $i; done; echo"], "1,2,3,\n"),
        (&["awk", "BEGIN { s=0; for(i=1;i<=100;i++) s+=i; printf \"%d %.6f\\n\", s, atan2(0,-1) }"], "5050 3.141593\n"),
        (&["expr", "6", "*", "7"], "42\n"),
    ];
    for (args, want) in cases {
        let (r, out) = busybox(&root, args);
        assert_eq!(r, Outcome::Exited(0), "busybox {args:?}: {out}");
        assert_eq!(&out, want, "busybox {args:?}");
    }
    let (r, out) = busybox(&root, &["cat", "/etc/os-release"]);
    assert_eq!(r, Outcome::Exited(0));
    assert!(out.contains("ID=alpine"), "{out}");
    let (r, out) = busybox(&root, &["ls", "/lib"]);
    assert_eq!(r, Outcome::Exited(0));
    assert!(out.contains("ld-musl-aarch64.so.1"), "{out}");
    let (r, out) = busybox(&root, &["sha256sum", "/etc/os-release"]);
    assert_eq!(r, Outcome::Exited(0));
    assert!(out.ends_with("  /etc/os-release\n") && out.len() == 64 + 2 + "/etc/os-release".len() + 1, "{out}");
    let (r, _) = busybox(&root, &["ls", "/nonexistent"]);
    assert_eq!(r, Outcome::Exited(1));
}
