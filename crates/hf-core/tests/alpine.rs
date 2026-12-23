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

/// One virtual machine at a time.
static VM: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Run `f` on a thread of its own, whose virtual machine is gone when it ends.
fn alone(f: fn()) {
    let _vm = VM.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(e) = std::thread::spawn(f).join() {
        std::panic::resume_unwind(e);
    }
}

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
    alone(|| {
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
    });
}

#[test]
fn shell_pipelines_signals_fork_and_exec() {
    alone(|| {
        let Some(root) = root() else {
            eprintln!("skipped: set HF_ALPINE_ROOT (see guest/fetch-alpine.sh)");
            return;
        };
        assert!(root.join("usr/bin/tr").is_file(), "re-run guest/fetch-alpine.sh: applet links (/usr/bin/tr ...) are missing");
        let cases: &[(&str, &str)] = &[
            ("echo a | cat", "a\n"),
            ("echo banana apple cherry | tr ' ' '\\n' | sort | xargs", "apple banana cherry\n"),
            ("x=$(echo hello | tr a-z A-Z); echo \"got $x\"", "got HELLO\n"),
            ("echo compress me | gzip -c | gzip -dc", "compress me\n"),
            ("yes | head -2", "y\ny\n"), // yes dies of SIGPIPE
            ("sh -c 'exit 7'; echo $?", "7\n"),
            ("nosuchcmd 2>/dev/null; echo $?", "127\n"),
            ("(echo sub; echo shell) | wc -l", "2\n"),
            ("seq 1 2000 | sort -rn | head -1", "2000\n"),
            ("trap 'echo caught' USR1; kill -USR1 $$; echo after", "caught\nafter\n"),
            ("trap 'echo bye' EXIT; echo working", "working\nbye\n"),
            ("sh -c 'kill -TERM $$'; echo $?", "Terminated\n143\n"), // ash reports the signal
            ("sleep 1 & wait; echo waited $?", "waited 0\n"),
            ("sleep 3600; echo slept", "slept\n"), // virtual time: no real hour
        ];
        for (script, want) in cases {
            let (r, out) = busybox(&root, &["sh", "-c", script]);
            assert_eq!(r, Outcome::Exited(0), "sh -c {script:?}: {out}");
            assert_eq!(&out, want, "sh -c {script:?}");
        }
    });
}

/// The clock goes on while a program is busy, and jumps over a sleep.
#[test]
fn the_clock_goes_with_busy_programs() {
    alone(|| {
        let Some(root) = root() else { return };
        let t = std::time::Instant::now();
        let script = "date +%s; i=0; while [ $i -lt 20000 ]; do i=$((i+1)); done; date +%s; sleep 100; date +%s";
        let (r, out) = busybox(&root, &["sh", "-c", script]);
        assert!(matches!(r, Outcome::Exited(0)), "{r:?}: {out}");
        let v: Vec<u64> = out.lines().map(|l| l.trim().parse().unwrap()).collect();
        let host = t.elapsed().as_secs();
        assert!(v[1] - v[0] >= host / 3 && v[1] - v[0] <= host + 1, "{v:?} in {host} s");
        assert!((100..110).contains(&(v[2] - v[1])), "{v:?}");
    });
}
