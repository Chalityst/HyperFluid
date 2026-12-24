//! `hf`: run raw AArch64 code or benchmark the Hyperfluid interpreter.

use std::time::Instant;

mod profile;

use hf_core::linux::{Outcome, Process, DEFAULT_RAM};
use hf_core::{asm, boot_raw, elf};

const USAGE: &str = "\
hyperfluid - AArch64 emulator (early prototype)

USAGE:
    hf run <program> [--root DIR] [--mem MiB] [--limit N] [--base ADDR] [--strace] [--ps] [-- ARGS...]
        Run an AArch64 Linux ELF executable (or a raw binary loaded
        at ADDR, default 0x400000) as a Linux user process.
        --root DIR makes a host folder the guest's `/` (files, and the dynamic
        linker and libraries of dynamically linked programs). With --root,
        <program> may be a guest path such as /bin/busybox.
        --strace prints every syscall. Arguments after `--` go to the guest.
    hf image <file> [--part NAME] [ls PATH | extract PATH DEST | decompress DEST]
        Look inside an Android disk image (GPT, ext4, EROFS, sparse): list its
        partitions, list a directory, or copy a tree out to a host folder.
    hf linux --image DIR --phone DIR [--light] [--cpus N] [--mb N] [--append TEXT]
        Start a phone on Android's own Linux kernel (Windows). --image is
        Google's unzipped emulator image; --phone keeps the phone's disks,
        made when missing. --light: 2 processors, 1536 MB, a smaller screen.
    hf bench [--iters N]
    hf gpu                      (the host OpenGL the renderer would use)
    hf hv                       (test the Windows Hypervisor Platform engine)
        Run a tight arithmetic loop and report interpreter speed (MIPS).
";

fn parse_u64(s: &str) -> Result<u64, String> {
    let s = s.replace('_', "");
    let r = match s.strip_prefix("0x") {
        Some(h) => u64::from_str_radix(h, 16),
        None => s.parse(),
    };
    r.map_err(|e| format!("bad number {s:?}: {e}"))
}

fn flag(args: &[String], name: &str) -> Result<Option<u64>, String> {
    match args.iter().position(|a| a == name) {
        Some(i) => args.get(i + 1).ok_or(format!("{name} needs a value")).and_then(|v| parse_u64(v)).map(Some),
        None => Ok(None),
    }
}

fn report(outcome: Outcome, retired: u64, secs: f64) {
    eprintln!(
        "[hf] {outcome:?}  {retired} instructions in {:.3}s  ({:.1} MIPS)",
        secs,
        retired as f64 / secs / 1e6
    );
    eprint!("{}", hf_core::jit::report());
    eprint!("{}", hf_core::hv::stats::report());
}

fn cmd_run(args: &[String]) -> Result<i32, String> {
    let (args, guest_args) = match args.iter().position(|a| a == "--") {
        Some(i) => (&args[..i], &args[i + 1..]),
        None => (args, &[][..]),
    };
    // The program is the first argument that is neither a flag nor a flag's value.
    let mut path = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--root" | "--mem" | "--limit" | "--base" => {
                it.next();
            }
            s if s.starts_with("--") => {}
            _ => {
                path = Some(a);
                break;
            }
        }
    }
    let path = path.ok_or("missing <program>")?;
    let root = args.iter().position(|a| a == "--root").map(|i| args.get(i + 1).ok_or("--root needs a value")).transpose()?;
    let root = root.map(std::path::PathBuf::from);
    let mem = flag(args, "--mem")?.map_or(DEFAULT_RAM, |m| m as usize * 1024 * 1024);
    let limit = flag(args, "--limit")?.unwrap_or(u64::MAX);
    // With --root, an absolute guest path like /bin/sh is looked up inside the root.
    // Symlinks are resolved inside the root, as the guest would see them.
    let in_root = root
        .as_ref()
        .filter(|_| path.starts_with('/'))
        .and_then(|r| hf_core::vfs::Vfs::new(Some(r.clone())).host_path(path))
        .filter(|p| p.is_file());
    let host_path = in_root.unwrap_or_else(|| std::path::PathBuf::from(path));
    let data = std::fs::read(&host_path).map_err(|e| format!("{}: {e}", host_path.display()))?;
    let mut p = if elf::is_elf(&data) {
        let mut argv = vec![path.as_str()];
        argv.extend(guest_args.iter().map(String::as_str));
        Process::from_elf(&data, &argv, &["PATH=/system/bin:/bin:/usr/bin", "ANDROID_ROOT=/system", "HOME=/"], mem, root)?
    } else {
        let base = flag(args, "--base")?.unwrap_or(0x40_0000);
        let m = boot_raw(base, mem, &data).map_err(|a| format!("binary does not fit in RAM (at {a:#x})"))?;
        Process::from_machine(m, base + data.len() as u64)
    };
    p.trace = args.iter().any(|a| a == "--strace");
    struct Flush;
    impl Drop for Flush {
        fn drop(&mut self) {
            hf_core::logd::flush();
        }
    }
    let _flush = Flush; // (after a panic, too)
    let t = Instant::now();
    let prof = std::env::var_os("HF_PROFILE").map(|_| profile::start());
    let out = p.run(&mut std::io::stdout().lock(), limit).map_err(|f| f.to_string())?;
    hf_core::logd::flush();
    report(out, p.instructions(), t.elapsed().as_secs_f64());
    if let Some(prof) = prof {
        eprint!("{}", prof.report(hf_core::jit::code_range()));
    }
    if args.iter().any(|a| a == "--ps") {
        eprintln!("[hf]   PID  INSTRUCTIONS  RUNNABLE  PROGRAM");
        for (pid, exe, n, run, at) in p.ps() {
            eprintln!("[hf] {pid:5} {n:13} {run:9}  {exe}  @ {at}");
        }
    }
    Ok(match out {
        Outcome::Exited(c) => c,
        Outcome::Signaled(s) => 128 + s,
        Outcome::Deadlock | Outcome::Stopped(_) => 1,
    })
}

/// sum = 0; for i in (1..=n).rev() { sum += i ^ (i << 1) }; exit(sum as i32)
fn bench_program(n: u64) -> Vec<u32> {
    use asm::*;
    let mut p = mov_imm(0, n);
    p.push(movz(1, 0, 0));
    // loop:
    p.push(0xD37F_F802); //   lsl  x2, x0, #1
    p.push(eor(true, 2, 2, 0)); // eor x2, x2, x0
    p.push(add(true, 1, 1, 2)); // add x1, x1, x2
    p.push(subs_imm(true, 0, 0, 1)); // subs x0, x0, #1
    p.push(b_cond(cond::NE, -16)); // b.ne loop
    p.push(mov(0, 1));
    p.extend(exit_seq());
    p
}

fn cmd_bench(args: &[String]) -> Result<i32, String> {
    let n = flag(args, "--iters")?.unwrap_or(200_000_000);
    let code = asm::to_bytes(&bench_program(n));
    let m = boot_raw(0x40_0000, 1 << 20, &code).map_err(|_| "boot failed")?;
    let mut p = Process::from_machine(m, 0x40_0000 + code.len() as u64);
    let t = Instant::now();
    let out = p.run(&mut std::io::sink(), u64::MAX).map_err(|f| f.to_string())?;
    report(out, p.instructions(), t.elapsed().as_secs_f64());
    Ok(0)
}

fn cmd_image(args: &[String]) -> Result<i32, String> {
    use hf_core::ext4;
    let file = std::path::PathBuf::from(args.first().ok_or("hf image needs a file")?);
    let mut rest: Vec<&str> = args[1..].iter().map(String::as_str).collect();
    let part = match rest.iter().position(|a| *a == "--part") {
        Some(i) => {
            let p = rest.get(i + 1).copied().ok_or("--part needs a name")?;
            rest.drain(i..i + 2);
            Some(p)
        }
        None => None,
    };
    let err = |e: std::io::Error| e.to_string();
    match rest.as_slice() {
        [] => {
            let parts = ext4::partitions(&file).map_err(err)?;
            if parts.is_empty() {
                println!("(no partition table: a bare filesystem)");
            }
            for (name, off, len) in parts {
                println!("{name:<16} offset {off:>12}  size {len:>12}");
            }
        }
        ["ls", path] => {
            let mut fs = ext4::open_image(&file, part).map_err(err)?;
            let dir = fs.lookup(path).map_err(err)?;
            for (name, ino) in fs.read_dir(&dir).map_err(err)? {
                let n = fs.inode(ino).map_err(err)?;
                let kind = match n.kind() {
                    ext4::S_IFDIR => "dir ",
                    ext4::S_IFLNK => "link",
                    _ => "file",
                };
                let extra = if n.kind() == ext4::S_IFLNK { format!(" -> {}", String::from_utf8_lossy(&fs.read_file(&n).map_err(err)?)) } else { String::new() };
                println!("{kind} {:>10}  {name}{extra}", n.size);
            }
        }
        ["decompress", dest] => {
            // A compressed APEX (.capex) holds the plain .apex, deflated.
            let apex = ext4::zip_member(&file, "original_apex").map_err(err)?.ok_or("not a compressed APEX (no original_apex)")?;
            std::fs::write(dest, &apex).map_err(err)?;
            println!("wrote {} bytes", apex.len());
        }
        ["extract", path, dest] => {
            let mut fs = ext4::open_image(&file, part).map_err(err)?;
            let t = Instant::now();
            let (files, dirs, links) = ext4::extract(&mut *fs, path, std::path::Path::new(dest)).map_err(err)?;
            println!("extracted {files} files, {dirs} directories, {links} symlinks in {:.1}s", t.elapsed().as_secs_f64());
        }
        _ => return Err(USAGE.into()),
    }
    Ok(0)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        Some("run") => cmd_run(&args[1..]),
        Some("bench") => cmd_bench(&args[1..]),
        Some("image") => cmd_image(&args[1..]),
        #[cfg(windows)]
        Some("linux") => hf_core::linuxvm::main(&args[1..]).map(|_| 0),
        Some("hv") => {
            #[cfg(windows)]
            let r = hf_core::whp::self_test().map(|r| print!("Windows Hypervisor Platform: working\n{r}"));
            #[cfg(not(windows))]
            let r = hf_core::whp::available();
            r.map(|_| 0).map_err(|e| format!("hypervisor: {e}"))
        }
        Some("gpu") => {
            match hf_core::gles::host_info() {
                Some(s) => println!("{s}"),
                None => println!("no host OpenGL"),
            }
            Ok(0)
        }
        _ => {
            eprint!("{USAGE}");
            Ok(2)
        }
    };
    match r {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("hf: {e}");
            std::process::exit(1);
        }
    }
}
