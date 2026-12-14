//! Floating point and NEON: runs guest/fpsimd (AArch64, hardware float, NEON,
//! auto-vectorized at opt-level 3) and checks every workload result is
//! bit-identical to the same source compiled natively for the host.

#[allow(dead_code)]
#[path = "../../../guest/common/workloads.rs"]
mod workloads;

use hf_core::linux::{Outcome, Process, DEFAULT_RAM};

const FPSIMD: &[u8] = include_bytes!("fixtures/fpsimd.elf");

fn run_guest() -> (Outcome, String) {
    let mut p = Process::from_elf(FPSIMD, &["fpsimd"], &[], DEFAULT_RAM, None).unwrap();
    let mut out = Vec::new();
    let r = p.run(&mut out, 500_000_000).unwrap_or_else(|f| panic!("guest faulted: {f}\noutput so far:\n{}", String::from_utf8_lossy(&out)));
    (r, String::from_utf8_lossy(&out).into_owned())
}

#[test]
fn workloads_match_host_bit_for_bit() {
    let (_, out) = run_guest();
    // Same inputs as guest main() with argc = 1.
    let expected = workloads::run_all(0x1234_5678, 0.03125, 1.0);
    for (name, want) in workloads::NAMES.iter().zip(expected) {
        let line = out.lines().find_map(|l| l.strip_prefix(&format!("{name}="))).unwrap_or_else(|| panic!("no {name} in output:\n{out}"));
        let got = u64::from_str_radix(line.trim_start_matches("0x"), 16).unwrap();
        assert_eq!(got, want, "workload {name}: guest {got:#x} != host {want:#x}\n{out}");
    }
}

#[test]
fn arm_specific_fp_semantics() {
    let (r, out) = run_guest();
    assert!(!out.contains("FAIL"), "{out}");
    assert!(out.contains("0 checks failed"), "{out}");
    assert_eq!(r, Outcome::Exited(0), "{out}");
}
