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
fn java_through_art() {
    let Some(root) = root() else {
        eprintln!("skipped: set HF_ANDROID_ROOT (see guest/fetch-android.sh)");
        return;
    };
    // Android's Java runtime: app_process starts ART with the precompiled
    // boot image (ARM64 code run by HyperFluid's CPU core) and Android's
    // JNI natives, and runs the abx tool's Java code: XML to Android Binary
    // XML and back. The boot class path is the one the boot generates
    // (derive_classpath), as on a device.
    let env = std::fs::read_to_string(root.join("data/system/environ/classpath")).unwrap_or_default();
    let var = |name: &str| env.lines().find_map(|l| l.strip_prefix(&format!("export {name} "))).unwrap_or("").trim().to_string();
    if var("BOOTCLASSPATH").is_empty() {
        eprintln!("skipped: boot the image once first (init_boots_and_starts_services writes the class path)");
        return;
    }
    let _ = std::fs::create_dir_all(root.join("data/local/tmp"));
    let script = format!(
        "export ANDROID_DATA=/data ANDROID_ROOT=/system ANDROID_ART_ROOT=/apex/com.android.art ANDROID_I18N_ROOT=/apex/com.android.i18n \
         ANDROID_TZDATA_ROOT=/apex/com.android.tzdata BOOTCLASSPATH={} DEX2OATBOOTCLASSPATH={}; cd /data/local/tmp && \
         echo '<hf><java runs=\"true\">hello</java></hf>' > hf.xml && xml2abx hf.xml hf.abx && abx2xml hf.abx - 2>/dev/null",
        var("BOOTCLASSPATH"),
        var("DEX2OATBOOTCLASSPATH")
    );
    let bin = std::fs::read(root.join("system/bin/sh")).unwrap();
    let mut p = Process::from_elf(&bin, &["/system/bin/sh", "-c", &script], &[], DEFAULT_RAM, Some(root.to_path_buf())).unwrap();
    let mut out = Vec::new();
    let r = p.run(&mut out, 4_000_000_000).unwrap_or_else(|f| panic!("faulted: {f}"));
    // (Android's XML serializer indents with \r\n.)
    let out = String::from_utf8_lossy(&out).replace("\r\n", "\n");
    assert_eq!(r, Outcome::Exited(0), "status {r:?}: {out}");
    assert!(out.contains("<hf>\n  <java runs=\"true\">hello</java>\n</hf>"), "{out:?}");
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
    let services = [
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
    ];
    // Without a screen surfaceflinger crashes and init starts it (and
    // zygote) again and again, so what runs at one moment is chance: look
    // now and then, until each service was there.
    let mut missing = services.to_vec();
    let mut procs = Vec::new();
    for step in 1..=24 {
        let r = p.run(&mut out, 250_000_000).unwrap_or_else(|f| panic!("init faulted: {f}"));
        assert_eq!(r, Outcome::Stopped(hf_core::Exit::Limit));
        procs = p.ps().into_iter().map(|(pid, exe, ..)| (pid, exe)).collect::<Vec<(u64, String)>>();
        assert!(procs.contains(&(1, "/system/bin/init".into())), "{procs:?}");
        missing.retain(|exe| !procs.iter().any(|(_, e)| e == exe));
        if missing.is_empty() {
            eprintln!("all services seen after {step} steps");
            return;
        }
    }
    panic!("never seen running: {missing:?}; now: {procs:?}");
}
