//! `hf`: run raw AArch64 code or benchmark the Hyperfluid interpreter.

use std::time::Instant;

use hf_core::{asm, boot_raw, linux, linux::Outcome};

const USAGE: &str = "\
hyperfluid - AArch64 emulator (early prototype)

USAGE:
    hf run <file.bin> [--base ADDR] [--mem MiB] [--limit N]
        Load a raw little-endian AArch64 binary at ADDR (default 0x400000),
        run it as a Linux user process (write/exit syscalls), print stats.
    hf bench [--iters N]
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
}

fn cmd_run(args: &[String]) -> Result<i32, String> {
    let path = args.first().filter(|a| !a.starts_with("--")).ok_or("missing <file.bin>")?;
    let base = flag(args, "--base")?.unwrap_or(0x40_0000);
    let mem = flag(args, "--mem")?.unwrap_or(64) as usize * 1024 * 1024;
    let limit = flag(args, "--limit")?.unwrap_or(u64::MAX);
    let code = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let mut m = boot_raw(base, mem, &code).map_err(|a| format!("binary does not fit in RAM (at {a:#x})"))?;
    let t = Instant::now();
    let out = linux::run(&mut m, &mut std::io::stdout().lock(), limit).map_err(|f| f.to_string())?;
    report(out, m.retired, t.elapsed().as_secs_f64());
    Ok(match out {
        Outcome::Exited(c) => c,
        Outcome::Stopped(_) => 1,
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
    let mut m = boot_raw(0x40_0000, 1 << 20, &code).map_err(|_| "boot failed")?;
    let t = Instant::now();
    let out = linux::run(&mut m, &mut std::io::sink(), u64::MAX).map_err(|f| f.to_string())?;
    report(out, m.retired, t.elapsed().as_secs_f64());
    Ok(0)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        Some("run") => cmd_run(&args[1..]),
        Some("bench") => cmd_bench(&args[1..]),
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
