//! Opt-in: real Android 14 programs (bionic) through Android's own dynamic
//! linker, from Google's AOSP ARM64 emulator image:
//!
//!   cargo build --release
//!   ./guest/fetch-android.sh /path/to/android-root
//!   HF_ANDROID_ROOT=/path/to/android-root cargo test --release --test android
//!
//! Skipped (passes trivially) when HF_ANDROID_ROOT is not set.

use std::path::{Path, PathBuf};

use hf_core::linux::{Outcome, Process, DEFAULT_RAM};

fn root() -> Option<PathBuf> {
    let r = PathBuf::from(std::env::var_os("HF_ANDROID_ROOT")?);
    if !r.join("system/bin/toybox").is_file() {
        panic!("HF_ANDROID_ROOT={} has no system/bin/toybox", r.display());
    }
    Some(r)
}

fn run(root: &Path, exe: &str, args: &[&str]) -> (Outcome, String) {
    let bin = std::fs::read(root.join(exe.trim_start_matches('/'))).unwrap();
    let mut argv = vec![exe];
    argv.extend(args);
    let env = ["PATH=/system/bin", "ANDROID_ROOT=/system", "HOME=/"];
    let mut p = Process::from_elf(&bin, &argv, &env, DEFAULT_RAM, Some(root.to_path_buf())).unwrap();
    let mut out = Vec::new();
    let r = p.run(&mut out, 2_000_000_000).unwrap_or_else(|f| panic!("{exe} {args:?} faulted: {f}"));
    (r, String::from_utf8_lossy(&out).into_owned())
}

#[test]
fn toybox_and_shell_through_bionic() {
    let Some(root) = root() else {
        eprintln!("skipped: set HF_ANDROID_ROOT (see guest/fetch-android.sh)");
        return;
    };
    let toybox = |args: &[&str]| run(&root, "/system/bin/toybox", args);
    assert_eq!(toybox(&["echo", "hello from android"]), (Outcome::Exited(0), "hello from android\n".into()));
    let (r, out) = toybox(&["uname", "-m"]);
    assert_eq!((r, out.as_str()), (Outcome::Exited(0), "aarch64\n"));
    let (r, out) = toybox(&["ls", "/system"]);
    assert_eq!(r, Outcome::Exited(0));
    assert!(out.contains("lib64") && out.contains("bin"), "{out}");
    let (r, out) = toybox(&["cat", "/system/build.prop"]);
    assert_eq!(r, Outcome::Exited(0));
    assert!(out.contains("ro.build.version.sdk=34"), "{}", &out[..out.len().min(400)]);
    let (r, out) = toybox(&["sha256sum", "/system/build.prop"]);
    assert_eq!(r, Outcome::Exited(0));
    assert_eq!(out.len(), 64 + 2 + "/system/build.prop".len() + 1, "{out}");
    // Android's shell (mksh): builtins, then pipelines, command
    // substitution and a SIGCHLD handler (fork, exec, pipes, signals).
    let (r, out) = run(&root, "/system/bin/sh", &["-c", "x=6; echo shell $((x*7))"]);
    assert_eq!((r, out.as_str()), (Outcome::Exited(0), "shell 42\n"));
    let script = "ls /apex | grep -c runtime; seq 1 2000 | sort -rn | head -1; echo $(uname -m) $(getprop ro.nonexistent)done";
    let (r, out) = run(&root, "/system/bin/sh", &["-c", script]);
    assert_eq!((r, out.as_str()), (Outcome::Exited(0), "1\n2000\naarch64 done\n"));
}

#[test]
fn properties_and_service_manager() {
    let Some(root) = root() else {
        eprintln!("skipped: set HF_ANDROID_ROOT (see guest/fetch-android.sh)");
        return;
    };
    // getprop reads the shared property area; setprop goes through the
    // property service socket, which refuses to change ro.* properties.
    let script = "getprop ro.build.version.sdk; getprop ro.product.cpu.abilist; getprop ro.build.fingerprint | grep -c :14/; \
                  setprop debug.hf.test hello && getprop debug.hf.test; setprop ro.build.version.sdk 99 2>/dev/null || echo refused; getprop ro.build.version.sdk";
    let (r, out) = run(&root, "/system/bin/sh", &["-c", script]);
    assert_eq!((r, out.as_str()), (Outcome::Exited(0), "34\narm64-v8a\n1\nhello\nrefused\n34\n"));
    // servicemanager over the Binder driver, queried by Android's service tool.
    let (r, out) = run(&root, "/system/bin/sh", &["-c", "servicemanager & sleep 1; service list; service check manager"]);
    assert_eq!(r, Outcome::Exited(0), "{out}");
    assert_eq!(out, "Found 1 services:\n0\tmanager: [android.os.IServiceManager]\nService manager: found\n");
}

#[test]
fn iptables_through_netfilter() {
    let Some(root) = root() else {
        eprintln!("skipped: set HF_ANDROID_ROOT (see guest/fetch-android.sh)");
        return;
    };
    // Android's iptables (legacy) reads and replaces whole tables through
    // netfilter's socket options; a chain written by iptables-restore reads
    // back with iptables -S, and IPv6 has tables of its own.
    let script = "printf '*filter\\n:hf_test - [0:0]\\n-A INPUT -j hf_test\\nCOMMIT\\n' | iptables-restore --noflush -w && \
                  iptables -w -S | grep hf_test; ip6tables -w -S | grep -c hf_test; true";
    let (r, out) = run(&root, "/system/bin/sh", &["-c", script]);
    assert_eq!((r, out.as_str()), (Outcome::Exited(0), "-N hf_test\n-A INPUT -j hf_test\n0\n"));
}

#[test]
fn init_boots_and_starts_services() {
    let Some(root) = root() else {
        eprintln!("skipped: set HF_ANDROID_ROOT (see guest/fetch-android.sh)");
        return;
    };
    // Android's own init (second stage): it loads properties, parses the
    // .rc files and runs the boot stages through `boot`, starting services
    // the way it does on a device: bpfloader loads the BPF programs, and
    // zygote and surfaceflinger start. It keeps running, so the run stops
    // at a budget.
    let bin = std::fs::read(root.join("system/bin/init")).unwrap();
    let mut p = Process::from_elf(&bin, &["/system/bin/init", "second_stage"], &[], DEFAULT_RAM, Some(root.to_path_buf())).unwrap();
    let mut out = Vec::new();
    let r = p.run(&mut out, 2_500_000_000).unwrap_or_else(|f| panic!("init faulted: {f}"));
    assert_eq!(r, Outcome::Stopped(hf_core::Exit::Limit));
    let procs: Vec<(u64, String)> = p.ps().into_iter().map(|(pid, exe, ..)| (pid, exe)).collect();
    let running = |exe: &str| procs.iter().any(|(_, e)| e == exe);
    assert!(procs.contains(&(1, "/system/bin/init".into())), "{procs:?}");
    for exe in [
        "/system/bin/ueventd",
        "/system/bin/logd",
        "/system/bin/lmkd",
        "/system/bin/servicemanager",
        "/system/bin/hwservicemanager",
        "/system/bin/vold",
        "/system/bin/tombstoned",
        "/system/bin/keystore2",
        "/apex/com.android.os.statsd/bin/statsd",
        "/system/bin/audioserver",
        "/system/bin/surfaceflinger",
        "/system/bin/app_process64", // zygote
        "/apex/com.android.adbd/bin/adbd",
        "/system/bin/netd",
    ] {
        assert!(running(exe), "{exe} not running: {procs:?}");
    }
}
